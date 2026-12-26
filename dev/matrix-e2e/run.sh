#!/usr/bin/env bash
#
# End-to-end test for the Matrix bridge.
#
# Runtime sync stays on loopback with `--transport http` (default) or
# `--transport static-iroh`. `--transport iroh` uses n0's public discovery and
# relays, so it needs internet access and can fail independently of Chaz.
#
# The test stands up a throwaway Synapse, registers two accounts on it, brings
# up a chaz daemon and a chaz-matrix bridge against a stub LLM, then sends a
# message from one account and asserts the stub's reply comes back out of the
# room. Everything it touches lives in one temporary directory and is deleted
# on the way out.
#
# What it actually proves: a message crosses Matrix into a session database,
# syncs to the agent peer, gets answered, and syncs back out to the room. That
# is the path that keeps breaking, and the one that used to need a human with a
# Matrix client to test.
#
# Usage:
#   dev/matrix-e2e/run.sh [--keep] [--timeout SECONDS] [--verbose]
#                         [--transport http|static-iroh|iroh] [--real-model | --threaded-only | --history-only]
#
#   --real-model run the opt-in capped smoke instead of the stub suite (see README)
#   --threaded-only
#               run only the threaded-sessions phase on a fresh fixture
#               (a full run invokes it after the main phase)
#   --history-only
#               run the opt-in direct-room history proof on loopback, with
#               the stub model and disposable daemon/bridge peers
#   --keep      leave the workspace in place and print its path
#   --timeout   seconds to wait for the reply (default 120)
#   --verbose   stream component logs to stderr as they are written
#   --transport eidetica sync transport between the two peers (default http).
#               `iroh` reaches public relay infrastructure — see above.
#
# Requires `synapse_homeserver`, `register_new_matrix_user`, `curl`, `jq`, and
# `python3` on PATH — `just e2e` supplies them. Binaries default to
# `target/debug`; override with CHAZ_BIN / CHAZ_MATRIX_BIN.

set -euo pipefail

KEEP=0
VERBOSE=0
REPLY_TIMEOUT=120
TRANSPORT="http"
REAL_MODEL=0
THREADS=0
HISTORY=0
while [[ $# -gt 0 ]]; do
	case "$1" in
	--threaded-only) THREADS=1 ;;
	--history-only) HISTORY=1 ;;
	--) ;; # `just` passes -- to separate its flags from ours; fall through to outer shift
	--keep) KEEP=1 ;;
	--real-model) REAL_MODEL=1 ;;
	--verbose) VERBOSE=1 ;;
	--timeout)
		[[ $# -ge 2 ]] || {
			echo "--timeout requires a value" >&2
			exit 2
		}
		REPLY_TIMEOUT="$2"
		if [[ ! $REPLY_TIMEOUT =~ ^[0-9]+$ ]]; then
			# Checked here rather than at first use: `wait_for` does arithmetic
			# on it, and a non-number there dies with a shell error that names
			# neither the flag nor the value.
			echo "--timeout requires a whole number of seconds, got: $REPLY_TIMEOUT" >&2
			exit 2
		fi
		shift
		;;
	--transport)
		[[ $# -ge 2 ]] || {
			echo "--transport requires a value (http, static-iroh, or iroh)" >&2
			exit 2
		}
		TRANSPORT="$2"
		if [[ $TRANSPORT != "http" && $TRANSPORT != "static-iroh" && $TRANSPORT != "iroh" ]]; then
			echo "invalid transport: $TRANSPORT (must be http, static-iroh, or iroh)" >&2
			exit 2
		fi
		shift
		;;
	*)
		echo "unknown argument: $1" >&2
		exit 2
		;;
	esac
	shift
done

if [[ $HISTORY -eq 1 ]]; then
	[[ $THREADS -eq 0 && $REAL_MODEL -eq 0 && $TRANSPORT == http ]] ||
		{ echo "history probe requires standalone loopback stub mode" >&2; exit 2; }
fi

if [[ $REAL_MODEL -eq 1 ]]; then
	[[ $THREADS -eq 0 ]] || { echo "--real-model and --threaded-only are mutually exclusive" >&2; exit 2; }
	[[ $TRANSPORT == http ]] || { echo "real-model smoke requires loopback http transport" >&2; exit 2; }
	for variable in MATRIX_E2E_MODEL_ENDPOINT MATRIX_E2E_MODEL MATRIX_E2E_INPUT_RATE MATRIX_E2E_OUTPUT_RATE MATRIX_E2E_EVIDENCE; do
		[[ -n ${!variable:-} ]] || { echo "missing $variable for --real-model" >&2; exit 2; }
	done
	mkdir -p "$MATRIX_E2E_EVIDENCE"
	[[ ! -e $MATRIX_E2E_EVIDENCE/result.json && ! -e $MATRIX_E2E_EVIDENCE/model.jsonl ]] || { echo "use a fresh evidence directory" >&2; exit 2; }
	REPLY_TIMEOUT=300
fi

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
HERE="$REPO_ROOT/dev/matrix-e2e"
CHAZ_BIN="${CHAZ_BIN:-$REPO_ROOT/target/debug/chaz}"
CHAZ_MATRIX_BIN="${CHAZ_MATRIX_BIN:-$REPO_ROOT/target/debug/chaz-matrix}"
E2EE_PROBE_BIN="${E2EE_PROBE_BIN:-$REPO_ROOT/target/debug/examples/e2ee_probe}"
HISTORY_FIXTURE_BIN="${HISTORY_FIXTURE_BIN:-$REPO_ROOT/target/debug/examples/matrix_history_fixture}"

IROH_TICKET_PROBE_BIN="$REPO_ROOT/target/debug/examples/iroh_ticket_probe"
BINS=("$CHAZ_BIN" "$CHAZ_MATRIX_BIN")
[[ $TRANSPORT != static-iroh ]] || BINS+=("$IROH_TICKET_PROBE_BIN")
[[ $REAL_MODEL -eq 1 ]] || BINS+=("$E2EE_PROBE_BIN")
[[ $HISTORY -eq 0 ]] || BINS+=("$HISTORY_FIXTURE_BIN")
for bin in "${BINS[@]}"; do
	if [[ ! -x $bin ]]; then
		echo "missing binary: $bin (build the harness binaries with 'just e2e')" >&2
		exit 2
	fi
done
for tool in synapse_homeserver register_new_matrix_user curl jq sqlite3 python3; do
	command -v "$tool" >/dev/null || {
		echo "missing tool: $tool (try 'just e2e', which provides them)" >&2
		exit 2
	}
done

# Check the stub's rejection paths as well as the happy transport path.
python3 "$HERE/test_stub_llm.py"

WORKSPACE="$(mktemp -d -t chaz-matrix-e2e-XXXXXX)"
PIDS=()
PAUSED_BRIDGE=""

log() { printf '\033[1;35m==>\033[0m [%ss] %s\n' "$SECONDS" "$*" >&2; }
fail() {
	printf '\033[1;31mFAIL:\033[0m %s\n' "$*" >&2
	# Preserve fixture rejection details even when default cleanup removes it.
	if [[ -f $WORKSPACE/stub-llm.log ]]; then
		grep -E '^stub_llm: twelve-round: (FAIL:|rejected request:)' "$WORKSPACE/stub-llm.log" >&2 || true
	fi
	exit 1
}

cleanup() {
	local status=$?
	if [[ -n $PAUSED_BRIDGE ]]; then kill -CONT "$PAUSED_BRIDGE" 2>/dev/null || true; fi
	# Kill children before removing the tree they are writing into, or Synapse
	# spends its shutdown logging failures against deleted paths.
	for pid in "${PIDS[@]:-}"; do
		kill -TERM "$pid" 2>/dev/null || true
	done
	for pid in "${PIDS[@]:-}"; do
		for _ in $(seq 1 50); do
			kill -0 "$pid" 2>/dev/null || break
			sleep 0.1
		done
		kill -KILL "$pid" 2>/dev/null || true
	done
	if [[ $REAL_MODEL -eq 1 && -f $WORKSPACE/model.jsonl ]]; then
		cp "$WORKSPACE/model.jsonl" "$MATRIX_E2E_EVIDENCE/model.jsonl"
	fi
	if [[ $KEEP -eq 1 ]]; then
		log "workspace kept at $WORKSPACE"
	else
		rm -rf "$WORKSPACE"
	fi
	exit $status
}
trap cleanup EXIT INT TERM HUP

# Ask the kernel for a port nobody is using. Racy in principle; the alternative
# is hardcoded ports that collide with a developer's running daemon, which is
# the failure that actually happens.
free_port() {
	python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()'
}

# Every curl in this script carries this cap. All of them talk to loopback,
# where a healthy answer takes milliseconds, so ten seconds only ever fires for
# a server that accepted the connection and then stopped responding — which is
# what turns a bounded poll loop into an unbounded one.
CURL_MAX_TIME=10

# Poll until a command succeeds. Every wait in this script is bounded: a
# harness that hangs is worse than one that fails, because CI will sit on it
# until the job timeout.
wait_for() {
	local what="$1" timeout="$2"
	shift 2
	for _ in $(seq 1 "$((timeout * 2))"); do
		if "$@" >/dev/null 2>&1; then return 0; fi
		sleep 0.5
	done
	fail "timed out after ${timeout}s waiting for $what"
}

# Exec a command with the kernel primed to TERM it when this harness dies.
# `cleanup` runs from a trap, and no trap runs after SIGKILL, so a hard-killed
# harness would otherwise strand every process it started — which is the leak
# that put stray daemons on developer machines. PR_SET_PDEATHSIG is Linux-only;
# elsewhere this is a plain exec and abrupt death leaks as it always did.
#
# Must be backgrounded by the caller. It `exec`s, so the wrapper does not linger
# as an extra process and `$!` names the command itself.
with_pdeathsig() {
	HOME="$FIXTURE_HOME" exec python3 -c '
import ctypes, os, signal, sys

PR_SET_PDEATHSIG = 1
parent = int(sys.argv[1])
if sys.platform == "linux":
    libc = ctypes.CDLL(None, use_errno=True)
    if libc.prctl(PR_SET_PDEATHSIG, signal.SIGTERM, 0, 0, 0) != 0:
        raise OSError(ctypes.get_errno(), "prctl(PR_SET_PDEATHSIG)")
    # The signal only fires for a death after the prctl call. The harness may
    # already be gone, and then nothing would ever reap what we are about to
    # exec, so check before committing.
    if os.getppid() != parent:
        sys.exit("harness exited before child startup")
os.execvp(sys.argv[2], sys.argv[2:])
' "$$" "$@"
}

# Start a process, log it into the workspace, and register it for cleanup. The
# pid lands in SPAWNED_PID rather than on stdout: a command substitution would
# run this in a subshell, where the PIDS append is discarded and the process
# survives the run.
SPAWNED_PID=""
spawn() {
	local name="$1"
	shift
	with_pdeathsig "$@" >"$WORKSPACE/$name.log" 2>&1 &
	SPAWNED_PID=$!
	PIDS+=("$SPAWNED_PID")
	if [[ $VERBOSE -eq 1 ]]; then
		# Feed the prefixer through a process substitution rather than a
		# pipeline: for a pipeline `$!` names the last command, so cleanup
		# would kill the prefixer and leave `tail -f` alive, still holding
		# this step's stderr. A CI step does not finish while a background
		# process holds its output pipe.
		#
		# `tail -f` never ends on its own, so it needs the death signal as much
		# as the component does; `sed` then exits on EOF by itself.
		with_pdeathsig tail -f "$WORKSPACE/$name.log" > >(sed "s/^/[$name] /" >&2) 2>/dev/null &
		PIDS+=($!)
	fi
}

# Drop a pid that has already exited from the cleanup list. A restart case
# leaves the old pid behind otherwise, and cleanup would send KILL to a number
# the kernel is free to have handed to something else by then.
retire_pid() {
	local target="$1" i
	for i in "${!PIDS[@]}"; do
		if [[ ${PIDS[$i]} == "$target" ]]; then
			unset 'PIDS[i]'
		fi
	done
}

# Wait for the bridge's HTTP sync listener to release its port before reuse.
restart_bridge() {
	local name="$1"
	kill -TERM "$BRIDGE_PID" 2>/dev/null || true
	wait_for "bridge to exit" 30 sh -c "! kill -0 $BRIDGE_PID 2>/dev/null"
	retire_pid "$BRIDGE_PID"
	if [[ $TRANSPORT == "http" ]]; then
		# SO_REUSEADDR as the bridge's listener sets it: TIME_WAIT is fine,
		# another live socket on the port is not.
		wait_for "bridge sync port to be released" 60 python3 -c \
			"import socket as s; k = s.socket(); k.setsockopt(s.SOL_SOCKET, s.SO_REUSEADDR, 1); k.bind(('127.0.0.1', $BRIDGE_SYNC_PORT)); k.listen()"
	fi
	spawn "$name" env RUST_LOG="$BRIDGE_RUST_LOG" "$CHAZ_MATRIX_BIN" --config "$BRIDGE_CONFIG"
	BRIDGE_PID="$SPAWNED_PID"
	BRIDGE_LOG="$WORKSPACE/$name.log"
}

SERVER_NAME="e2e.test"
SYNAPSE_PORT="$(free_port)"
PROXY_PORT="$(free_port)"
# Seconds the daemon waits for a tool-approval decision before timing it out.
APPROVAL_TIMEOUT=90
STUB_PORT="$(free_port)"
if [[ $TRANSPORT == static-iroh ]]; then
	# Keep both UDP sockets open while picking ports so they cannot coincide.
	# Release before Chaz binds; Eidetica fails rather than moving a busy bind.
	SYNC_PORTS="$(python3 -c 'import socket as s
with s.socket(s.AF_INET, s.SOCK_DGRAM) as daemon, s.socket(s.AF_INET, s.SOCK_DGRAM) as bridge:
    for sock in (daemon, bridge):
        sock.bind(("127.0.0.1", 0))
    print(daemon.getsockname()[1], bridge.getsockname()[1])')"
	read -r DAEMON_SYNC_PORT BRIDGE_SYNC_PORT <<<"$SYNC_PORTS"
else
	DAEMON_SYNC_PORT="$(free_port)"
	BRIDGE_SYNC_PORT="$(free_port)"
fi
HOMESERVER="http://127.0.0.1:$SYNAPSE_PORT"
MARKER="e2e-reply-$$-$(date +%s)"
PROMPT="ping from the puppet"

# Credentials are generated per run and never leave this directory. There is no
# account here worth protecting, but a fixed password in a repo is a habit
# worth not forming.
AGENT_PASSWORD="$(head -c 18 /dev/urandom | base64)"
PUPPET_PASSWORD="$(head -c 18 /dev/urandom | base64)"
STRANGER_PASSWORD="$(head -c 18 /dev/urandom | base64)"

export XDG_CONFIG_HOME="$WORKSPACE/xdg-config"
FIXTURE_HOME="$WORKSPACE/home"
mkdir -p "$XDG_CONFIG_HOME" "$FIXTURE_HOME"

log "workspace: $WORKSPACE"
log "synapse :$SYNAPSE_PORT  stub-llm :$STUB_PORT  daemon-sync :$DAEMON_SYNC_PORT  bridge-sync :$BRIDGE_SYNC_PORT"
log "transport: $TRANSPORT"

# Both peers are direct Eidetica owners. Stable loopback ports and persisted
# Iroh identities keep native tickets valid across short-lived admin commands
# and all the peer restarts below, without discovery or ticket rewriting.
if [[ $TRANSPORT == "http" ]]; then
	EIDETICA_SYNC_DAEMON="  sync:\n    http_listen: \"127.0.0.1:$DAEMON_SYNC_PORT\""
	EIDETICA_SYNC_BRIDGE="  sync:\n    http_listen: \"127.0.0.1:$BRIDGE_SYNC_PORT\""
elif [[ $TRANSPORT == static-iroh ]]; then
	EIDETICA_SYNC_DAEMON="  sync:\n    iroh_loopback_test_port: $DAEMON_SYNC_PORT"
	EIDETICA_SYNC_BRIDGE="  sync:\n    iroh_loopback_test_port: $BRIDGE_SYNC_PORT"
else
	EIDETICA_SYNC_DAEMON="  sync:\n    iroh: true"
	EIDETICA_SYNC_BRIDGE="  sync:\n    iroh: true"
fi
# Keep provisioning on the same dependency as the consumer. A local immutable
# flake override is allowed while that revision is not published.
EIDETICA_FLAKE="${EIDETICA_FLAKE:-git+https://github.com/arcuru/eidetica?rev=$(sed -n 's/^eidetica = .*rev = "\([^"]*\)".*/\1/p' "$REPO_ROOT/Cargo.toml")}"

# ---------------------------------------------------------------- stub LLM ---
MODEL_NAME=stub
if [[ $REAL_MODEL -eq 1 ]]; then
	log "starting capped real-model relay (900s/run, six calls, USD 0.10 reserved maximum)"
	MODEL_NAME="$MATRIX_E2E_MODEL"
	spawn real-model python3 "$HERE/real_model.py" --port "$STUB_PORT" --trace "$WORKSPACE/model.jsonl"
	trap 'exit 124' TERM
	spawn deadline bash -c 'sleep 900 & timer=$!; trap '"'"'kill "$timer" 2>/dev/null; exit'"'"' TERM; wait "$timer" && kill -TERM "$1"' _ "$$"
else
	log "starting stub LLM"
	spawn stub-llm python3 "$HERE/stub_llm.py" "$STUB_PORT" "$MARKER"
fi
wait_for "stub LLM" 30 curl -sf --max-time "$CURL_MAX_TIME" "http://127.0.0.1:$STUB_PORT/v1/models"

# ----------------------------------------------------------------- synapse ---
log "generating synapse config"
SYNAPSE_DIR="$WORKSPACE/synapse"
mkdir -p "$SYNAPSE_DIR"
synapse_homeserver \
	--server-name "$SERVER_NAME" \
	--config-path "$SYNAPSE_DIR/homeserver.yaml" \
	--generate-config \
	--report-stats=no \
	--data-directory "$SYNAPSE_DIR" >"$WORKSPACE/synapse-config.log" 2>&1

python3 - "$SYNAPSE_DIR/homeserver.yaml" "$SYNAPSE_PORT" "$SYNAPSE_DIR" <<'PY'
import os
import sys

import yaml

path, port, synapse_dir = sys.argv[1], int(sys.argv[2]), sys.argv[3]
with open(path) as fh:
    cfg = yaml.safe_load(fh)

# The generated log config names its file relative to the working directory, so
# Synapse drops a homeserver.log wherever the harness was invoked from — which
# for `just e2e` is the repo root. Pin it inside the workspace so a test run
# leaves nothing behind to be committed by accident.
log_config_path = cfg.get("log_config")
if log_config_path and os.path.exists(log_config_path):
    with open(log_config_path) as fh:
        log_cfg = yaml.safe_load(fh)
    for handler in (log_cfg.get("handlers") or {}).values():
        if isinstance(handler, dict) and "filename" in handler:
            handler["filename"] = os.path.join(
                synapse_dir, os.path.basename(handler["filename"])
            )
    with open(log_config_path, "w") as fh:
        yaml.safe_dump(log_cfg, fh)

# Registration is open because the harness mints its own accounts; this server
# is reachable only on loopback and is deleted when the run ends.
cfg["enable_registration"] = True
cfg["enable_registration_without_verification"] = True
cfg["registration_shared_secret"] = "e2e-registration-secret"

# No federation: nothing outside this machine should be contactable, and a test
# that can reach the public internet is a test that can fail because of it.
cfg["federation_domain_whitelist"] = []
cfg["send_federation"] = False

cfg["listeners"] = [
    {
        "port": port,
        "bind_addresses": ["127.0.0.1"],
        "type": "http",
        "tls": False,
        "x_forwarded": False,
        "resources": [{"names": ["client"], "compress": False}],
    }
]

# Rate limits exist to protect a public server. Here they only make a burst of
# test traffic flaky.
for key in (
    "rc_message",
    "rc_registration",
    "rc_login",
    "rc_joins",
    "rc_invites",
):
    cfg.pop(key, None)
cfg["rc_message"] = {"per_second": 1000, "burst_count": 1000}
cfg["rc_login"] = {
    "address": {"per_second": 1000, "burst_count": 1000},
    "account": {"per_second": 1000, "burst_count": 1000},
    "failed_attempts": {"per_second": 1000, "burst_count": 1000},
}

with open(path, "w") as fh:
    yaml.safe_dump(cfg, fh)
PY

log "starting synapse"
spawn synapse synapse_homeserver --config-path "$SYNAPSE_DIR/homeserver.yaml"
wait_for "synapse" 120 curl -sf --max-time "$CURL_MAX_TIME" "$HOMESERVER/_matrix/client/versions"

# Exercise real SDK redelivery: duplicate thread events, or inject saved
# pre-join and pre-clear events in the ordinary phase.
BRIDGE_HOMESERVER="$HOMESERVER"
if [[ $HISTORY -eq 1 ]]; then
	BRIDGE_HOMESERVER="http://127.0.0.1:$PROXY_PORT"
	spawn history-proxy python3 "$HERE/duplicate_sync.py" "$PROXY_PORT" "$SYNAPSE_PORT" --hold-history "$WORKSPACE/hold-history"
	wait_for "history proxy" 30 curl -sf --max-time "$CURL_MAX_TIME" "$BRIDGE_HOMESERVER/_matrix/client/versions"
elif [[ $REAL_MODEL -eq 0 ]]; then
	BRIDGE_HOMESERVER="http://127.0.0.1:$PROXY_PORT"
	replay=()
	[[ $THREADS -eq 1 ]] || replay=(--replay "$WORKSPACE/clear-replay.json")
	spawn duplicate-sync python3 "$HERE/duplicate_sync.py" "$PROXY_PORT" "$SYNAPSE_PORT" "${replay[@]}"
	wait_for "sync proxy" 30 curl -sf --max-time "$CURL_MAX_TIME" "$BRIDGE_HOMESERVER/_matrix/client/versions"
fi

log "registering accounts"
for pair in "agent:$AGENT_PASSWORD" "puppet:$PUPPET_PASSWORD" "stranger:$STRANGER_PASSWORD"; do
	user="${pair%%:*}"
	pass="${pair#*:}"
	log "registering @$user:$SERVER_NAME"
	registration_start=$SECONDS
	if register_new_matrix_user \
		-c "$SYNAPSE_DIR/homeserver.yaml" \
		-u "$user" -p "$pass" --no-admin \
		"$HOMESERVER" >"$WORKSPACE/register-$user.log" 2>&1; then
		log "registered @$user:$SERVER_NAME in $((SECONDS - registration_start))s"
	else
		rc=$?
		log "registration of @$user:$SERVER_NAME failed after $((SECONDS - registration_start))s (exit $rc)"
		fail "could not register @$user:$SERVER_NAME (see $WORKSPACE/register-$user.log)"
	fi
done

AGENT_MXID="@agent:$SERVER_NAME"
PUPPET_MXID="@puppet:$SERVER_NAME"
STRANGER_MXID="@stranger:$SERVER_NAME"

# ------------------------------------------------------------ chaz configs ---
DAEMON_CONFIG="$WORKSPACE/daemon.yaml"
BRIDGE_CONFIG="$WORKSPACE/bridge.yaml"
IMAGE_DAEMON_CONFIG=""
IMAGE_BRIDGE_CONFIG=""
if [[ $THREADS -eq 0 && $REAL_MODEL -eq 0 ]]; then
	# The configured absolute binary is entirely local. An unexpected call or
	# argument fails rather than reaching a real generator or provider.
	mkdir -m 700 "$WORKSPACE/image-handoff"
	printf '%s' 'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGOQWd0HAAI8AVbKoST0AAAAAElFTkSuQmCC' |
		base64 -d >"$WORKSPACE/sample.png"
	# Another valid still PNG, so substitution reaches the digest check.
	printf '%s' 'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC' |
		base64 -d >"$WORKSPACE/replacement.png"
	cat >"$WORKSPACE/generate-png" <<'EOF'
#!/bin/sh
set -eu
[ "$#" -eq 4 ] && [ "$1" = --caller ] && [ "$2" = chaz ] && [ "$3" = -- ] || exit 2
case "$4" in good|missing|mismatch|stale) ;; *) exit 2 ;; esac
fixture=${0%/*}
umask 077
touch "$fixture/$4.generator-ready"
if [ "$4" != good ]; then
    for i in $(seq 1 180); do
        [ ! -e "$fixture/$4.release" ] || break
        sleep 1
    done
    [ -e "$fixture/$4.release" ] || exit 3
fi
cp "$fixture/sample.png" "${AVA_IMAGEGEN_DIR:?}/generated.png"
# This is deliberately not a usable path. Provenance is the successful
# invocation and its private output directory, not its stdout.
echo /do-not-read-this-path.png
EOF
	chmod 700 "$WORKSPACE/generate-png"
	IMAGE_BRIDGE_CONFIG="matrix_image:\n  handoff_dir: \"$WORKSPACE/image-handoff\""
	IMAGE_DAEMON_CONFIG="$IMAGE_BRIDGE_CONFIG\n  generator: \"$WORKSPACE/generate-png\"\nsecurity:\n  tool_policies:\n    matrix__generate_image:\n      approval: never"
fi

# The threaded phase exercises in-thread approvals of `calculate`; the
# ordinary phase's twelve-round case runs it unattended.
THREADED_APPROVALS=""
if [[ $THREADS -eq 1 ]]; then
	THREADED_APPROVALS="security:\n  tool_policies:\n    calculate:\n      approval: always"
fi
cat >"$DAEMON_CONFIG" <<EOF
state_dir: "$WORKSPACE/state-daemon"
execution: executor
eidetica:
  connection: "sqlite://$WORKSPACE/state-daemon/eidetica.db"
  login:
    username: chaz
    password: test-password
$(printf '%b' "$EIDETICA_SYNC_DAEMON")

backends:
  - name: stub
    type: openaicompatible
    api_base: "http://127.0.0.1:$STUB_PORT/v1"
    api_key: "not-a-real-key"
    models:
      - name: "$MODEL_NAME"

default_agents: [chaz]
approvals:
  timeout: $APPROVAL_TIMEOUT
$(printf '%b' "$THREADED_APPROVALS")
$(printf '%b' "$IMAGE_DAEMON_CONFIG")
EOF

mkdir -p "$WORKSPACE/state-daemon" "$WORKSPACE/state-bridge"
log "initialising daemon Eidetica store"
nix run "$EIDETICA_FLAKE" -- \
	daemon --data-dir "$WORKSPACE/state-daemon" init --username chaz --password test-password \
	>>"$WORKSPACE/bringup.log" 2>&1 || fail "could not initialise daemon Eidetica store (see $WORKSPACE/bringup.log)"
# Agents live in their Agent DBs, never in root config: create the fixture
# agent through administration, with no model turn.
log "creating the fixture agent"
HOME="$FIXTURE_HOME" "$CHAZ_BIN" --config "$DAEMON_CONFIG" cmd "/agent new chaz model=$MODEL_NAME system_prompt=fixture" \
	>>"$WORKSPACE/bringup.log" 2>&1 || fail "/agent new failed (see $WORKSPACE/bringup.log)"
# The bridge's store is provisioned the same explicit way: the connector
# never creates one, and the legacy `chaz-matrix` login is what its config
# names.
log "initialising bridge Eidetica store"
nix run "$EIDETICA_FLAKE" -- \
	daemon --data-dir "$WORKSPACE/state-bridge" init --username chaz-matrix --password test-password \
	>>"$WORKSPACE/bringup.log" 2>&1 || fail "could not initialise bridge Eidetica store (see $WORKSPACE/bringup.log)"

# The bridge's connector block, shared by both renderings of its config.
BRIDGE_EIDETICA="execution: client
eidetica:
  connection: \"sqlite://$WORKSPACE/state-bridge/eidetica.db\"
  login:
    username: chaz-matrix
    password: test-password
$(printf '%b' "$EIDETICA_SYNC_BRIDGE")"

# ------------------------------------------------------------- bring-up ------
# The sequence that removes the human: ask the bridge which key to trust,
# pre-authorize it, and hand over a ticket. Pre-authorized access bootstraps
# without the /sharing approve round-trip.
log "reading bridge identity"
cat >"$BRIDGE_CONFIG" <<EOF
unlock_password: e2e-bridge-unlock
label: e2e-matrix
state_dir: "$WORKSPACE/state-bridge"
$BRIDGE_EIDETICA
logins: []
EOF

BRIDGE_KEY="$("$CHAZ_MATRIX_BIN" --config "$BRIDGE_CONFIG" --print-pubkey 2>>"$WORKSPACE/bringup.log")"
[[ -n $BRIDGE_KEY ]] || fail "bridge did not report a public key (see $WORKSPACE/bringup.log)"
log "bridge key: $BRIDGE_KEY"

log "pre-authorizing the bridge on the daemon"
HOME="$FIXTURE_HOME" "$CHAZ_BIN" --config "$DAEMON_CONFIG" cmd "/agent invite chaz $BRIDGE_KEY write" \
	>>"$WORKSPACE/bringup.log" 2>&1 || fail "/agent invite failed (see $WORKSPACE/bringup.log)"

log "minting the access ticket"
TICKET="$({ HOME="$FIXTURE_HOME" "$CHAZ_BIN" --config "$DAEMON_CONFIG" cmd '/agent share chaz' 2>>"$WORKSPACE/bringup.log" || true; } |
	grep -o 'eidetica:[^[:space:]]*' | head -1)"
[[ -n $TICKET ]] || fail "/agent share produced no ticket (see $WORKSPACE/bringup.log)"

if [[ $TRANSPORT == "http" ]]; then
	# Drop iroh hints: the daemon mints a fresh endpoint every start, so a recorded
	# one is already stale, and sync pays a full timeout per dead address. Both
	# processes are on loopback, where the http hint is what connects.
	#
	# Cut each hint at the next separator rather than with a shell glob. Globs are
	# greedy, so `&pr=iroh:*` deletes everything after the first iroh hint —
	# including the http hint, whenever the daemon happens to order iroh first.
	#
	# Three expressions because the hint's separator depends on its position: a
	# hint in first query position is introduced by `?`, and the `?` has to
	# survive if another hint follows it.
	TICKET="$(printf '%s' "$TICKET" |
		sed -e 's/&pr=iroh:[^&]*//g' \
			-e 's/?pr=iroh:[^&]*&/?/' \
			-e 's/?pr=iroh:[^&]*$//')"
	case "$TICKET" in
	*"pr=http:"*) ;;
	*) fail "ticket carries no loopback address hint: $TICKET" ;;
	esac
	# HTTP does not learn a return route from the bridge's handshake. Take
	# the device key from its local store, not the login or the invite key.
	DEVICE_KEY="$("$CHAZ_MATRIX_BIN" --config "$BRIDGE_CONFIG" --print-device-key 2>>"$WORKSPACE/bringup.log")"
	AGENT_DB="${TICKET#*db=}"
	AGENT_DB="${AGENT_DB%%&*}"
	[[ -n $DEVICE_KEY && -n $AGENT_DB ]] || fail "missing bridge device key or agent database ID"
	sed -i "/^    http_listen:/a\\    http_peers: [{device_key: '$DEVICE_KEY', database: '$AGENT_DB', address: '127.0.0.1:$BRIDGE_SYNC_PORT'}]" "$DAEMON_CONFIG"
elif [[ $TRANSPORT == static-iroh ]]; then
	# Validate the exact ticket passed to the bridge, without stripping hints.
	EXPECTED_SOCKET="127.0.0.1:$DAEMON_SYNC_PORT"
	"$IROH_TICKET_PROBE_BIN" "$TICKET" "$EXPECTED_SOCKET" || fail "invalid static-Iroh bootstrap ticket"
	# The same valid ticket must fail for the right reason with an HTTP fallback.
	if PROBE_ERROR="$("$IROH_TICKET_PROBE_BIN" "$TICKET&pr=http:127.0.0.1:1" "$EXPECTED_SOCKET" 2>&1)"; then
		fail "static-Iroh ticket check accepted an HTTP hint"
	fi
	[[ $PROBE_ERROR == 'Error: unexpected HTTP hint in static-Iroh ticket' ]] ||
		fail "HTTP-hint control failed for the wrong reason: $PROBE_ERROR"
	log "static-Iroh ticket check rejected HTTP fallback"
else
	# Assert the run is actually on the P2P path. The daemon only binds an
	# http sync listener when `eidetica.sync.http_listen` is set, which this
	# mode leaves out — but a future default that reintroduces a bind would
	# turn this mode back into the http mode under a different name, silently.
	case "$TICKET" in
	*"pr=iroh:"*) ;;
	*) fail "ticket carries no iroh address hint: $TICKET" ;;
	esac
	case "$TICKET" in
	*"pr=http:"*) fail "ticket carries an http address hint in iroh mode: $TICKET" ;;
	esac
fi

cat >"$BRIDGE_CONFIG" <<EOF
unlock_password: e2e-bridge-unlock
label: e2e-matrix
state_dir: "$WORKSPACE/state-bridge"
$BRIDGE_EIDETICA
$(printf '%b' "$IMAGE_BRIDGE_CONFIG")

logins:
  - agent: chaz
    ticket: "$TICKET"
    type: matrix
    homeserver_url: "$BRIDGE_HOMESERVER"
    username: "$AGENT_MXID"
    password: "$AGENT_PASSWORD"
    allow_list: "$PUPPET_MXID"
    workspace_manager: "$PUPPET_MXID"
EOF

# ------------------------------------------------------------- processes -----
if [[ $HISTORY -eq 1 ]]; then
	source "$HERE/history-proof.sh"
	exit 0
fi

log "starting daemon"
spawn daemon "$CHAZ_BIN" --config "$DAEMON_CONFIG" daemon
DAEMON_PID="$SPAWNED_PID"
wait_for "daemon" 90 grep -q "daemon ready" "$WORKSPACE/daemon.log"

# The bridge's own crate runs at debug so its message-routing decisions are
# visible; everything else stays at info. A case about a message that must be
# ignored asserts on the line the bridge writes when it drops one, which is the
# only direct evidence that the drop happened — and the rest of the tree at
# debug would bury it under matrix-sdk's sync traffic.
BRIDGE_RUST_LOG="info,chaz_matrix_bridge=debug,chaz_core::session::transport=debug"

# Which log file the live bridge is writing to. The restart case respawns it
# under a second name, and the group-room cases run after that.
BRIDGE_LOG="$WORKSPACE/bridge.log"

# Every bridge deployed before encryption support holds a session file with an
# empty crypto store path and passphrase, for a device that never uploaded
# keys. Start this run from one, so the first bridge start takes the upgrade
# path a real deployment takes rather than the fresh-login path.
# The directory uses the name earlier releases gave it, so the bridge must
# adopt it in place rather than start a new device under the v1 name.
LOGIN_STATE_DIR="$WORKSPACE/state-bridge/matrix/_agent_e2e_test"
log "seeding a pre-encryption bridge session"
LEGACY_LOGIN="$(curl -sS --max-time "$CURL_MAX_TIME" -X POST -H 'Content-Type: application/json' \
	-d "$(jq -nc --arg p "$AGENT_PASSWORD" \
		'{type:"m.login.password",identifier:{type:"m.id.user",user:"agent"},password:$p,initial_device_display_name:"chaz"}')" \
	"$HOMESERVER/_matrix/client/v3/login")"
LEGACY_DEVICE="$(jq -r '.device_id // empty' <<<"$LEGACY_LOGIN")"
[[ -n $LEGACY_DEVICE ]] || fail "could not log the agent in to seed a legacy session"
mkdir -p "$LOGIN_STATE_DIR"
jq -c --arg hs "$BRIDGE_HOMESERVER" '{
	client_session: {homeserver: $hs, db_path: "", passphrase: ""},
	user_session: {user_id: .user_id, device_id: .device_id, access_token: .access_token}
}' <<<"$LEGACY_LOGIN" >"$LOGIN_STATE_DIR/session"

log "starting bridge"
spawn bridge env RUST_LOG="$BRIDGE_RUST_LOG" "$CHAZ_MATRIX_BIN" --config "$BRIDGE_CONFIG"
BRIDGE_PID="$SPAWNED_PID"
wait_for "bridge matrix login" 120 grep -q "The client is ready" "$WORKSPACE/bridge.log"

# The maintenance path must never race the live bridge's encrypted store.
if "$CHAZ_MATRIX_BIN" --config "$BRIDGE_CONFIG" keys status >"$WORKSPACE/maintenance-contention.log" 2>&1; then
	fail "maintenance opened a store owned by the running bridge"
fi
grep -q 'Matrix store is in use' "$WORKSPACE/maintenance-contention.log" ||
	fail "maintenance contention did not fail at store ownership"
printf '\033[1;32mPASS\033[0m — live bridge rejects concurrent key maintenance\n' >&2

if grep -qi "pending owner approval" "$WORKSPACE/bridge.log"; then
	fail "bridge is waiting on manual approval — pre-authorization did not take (see $WORKSPACE/bridge.log)"
fi

grep -q "Upgrading pre-encryption Matrix session" "$WORKSPACE/bridge.log" ||
	fail "bridge did not upgrade the pre-encryption session (see $WORKSPACE/bridge.log)"
[[ $(jq -r '.user_session.device_id' "$LOGIN_STATE_DIR/session") == "$LEGACY_DEVICE" ]] ||
	fail "bridge replaced the pre-encryption device instead of upgrading it"
[[ -n $(jq -r '.client_session.passphrase' "$LOGIN_STATE_DIR/session") ]] ||
	fail "upgraded session has no crypto store passphrase"
[[ $(stat -c %a "$LOGIN_STATE_DIR/session") == 600 && $(stat -c %a "$LOGIN_STATE_DIR") == 700 ]] ||
	fail "session file or login state dir is readable by others"
AGENT_DEVICE_KEY="$(jq -r '.client_session.device_ed25519_key // empty' "$LOGIN_STATE_DIR/session")"
[[ -n $AGENT_DEVICE_KEY ]] || fail "upgraded session did not record the device key"
[[ $(printf 'chaz-matrix-login-state-v1\n%s' "$AGENT_MXID" | sha256sum) == $(sha256sum <"$LOGIN_STATE_DIR/login-id") && $(stat -c %a "$LOGIN_STATE_DIR/login-id") == 600 ]] ||
	fail "adopted legacy login dir has no private login-id marker for the agent"
[[ $(find "$WORKSPACE/state-bridge/matrix" -mindepth 1 -maxdepth 1 | wc -l) == 1 ]] ||
	fail "bridge created another login dir instead of adopting the legacy one in place"
grep -q "using legacy-named directory in place" "$WORKSPACE/bridge.log" ||
	fail "bridge did not report adopting the legacy login dir"
printf '\033[1;32mPASS\033[0m — legacy login dir adopted in place and marked\n' >&2

# Preserve the daemon's pre-conversation state. Restoring it below models the
# observed failure: the daemon's copied state knows the agent and bridge but
# predates the room session, while the bridge retains that existing session.
# The next Matrix event must make the bridge re-publish the session or the
# restored daemon can never discover and pull its tree.
if [[ $THREADS -eq 0 ]]; then
DAEMON_PRE_SESSION_STATE="$WORKSPACE/state-daemon-pre-session"
log "snapshotting daemon state before the first channel session"
kill -TERM "$DAEMON_PID"
wait_for "daemon to exit for state snapshot" 30 sh -c "! kill -0 $DAEMON_PID 2>/dev/null"
retire_pid "$DAEMON_PID"
cp -a "$WORKSPACE/state-daemon" "$DAEMON_PRE_SESSION_STATE"
spawn daemon-after-snapshot "$CHAZ_BIN" --config "$DAEMON_CONFIG" daemon
DAEMON_PID="$SPAWNED_PID"
wait_for "daemon after state snapshot" 120 grep -q "daemon ready" "$WORKSPACE/daemon-after-snapshot.log"

fi

# --------------------------------------------------------------- puppet ------
mx() {
	local method="$1" path="$2" token="${3:-}" body="${4:-}"
	local args=(-sS --max-time "$CURL_MAX_TIME" -X "$method" -H 'Content-Type: application/json')
	[[ -n $token ]] && args+=(-H "Authorization: Bearer $token")
	[[ -n $body ]] && args+=(-d "$body")
	curl "${args[@]}" "$HOMESERVER$path"
}

log "puppet logging in"
PUPPET_TOKEN="$(mx POST /_matrix/client/v3/login "" "$(jq -nc \
	--arg u puppet --arg p "$PUPPET_PASSWORD" \
	'{type:"m.login.password",identifier:{type:"m.id.user",user:$u},password:$p}')" |
	jq -r '.access_token // empty')"
[[ -n $PUPPET_TOKEN ]] || fail "puppet could not log in"

log "creating the room"
# Unencrypted, so these cases keep covering plaintext rooms. The encrypted
# cases have their own room further down.
ROOM_ID="$(mx POST /_matrix/client/v3/createRoom "$PUPPET_TOKEN" "$(jq -nc \
	--arg agent "$AGENT_MXID" \
	'{preset:"trusted_private_chat",is_direct:true,invite:[$agent]}')" |
	jq -r '.room_id // empty')"
[[ -n $ROOM_ID ]] || fail "could not create a room"
log "room: $ROOM_ID"

log "waiting for the bridge to accept the invite"
agent_joined() {
	mx GET "/_matrix/client/v3/rooms/$(jq -rn --arg r "$ROOM_ID" '$r|@uri')/joined_members" \
		"$PUPPET_TOKEN" | jq -e --arg a "$AGENT_MXID" '.joined | has($a)'
}
wait_for "the agent to join the room" 90 agent_joined

if [[ $REAL_MODEL -eq 1 ]]; then
	source "$HERE/real-smoke.sh"
	exit 0
fi

log "sending the prompt"
PROMPT_DATE_BEFORE="$(date -u +%F)"
TXN="e2e-$(date +%s%N)"
mx PUT "/_matrix/client/v3/rooms/$(jq -rn --arg r "$ROOM_ID" '$r|@uri')/send/m.room.message/$TXN" \
	"$PUPPET_TOKEN" "$(jq -nc --arg b "$PROMPT" '{msgtype:"m.text",body:$b}')" >/dev/null

log "waiting up to ${REPLY_TIMEOUT}s for the reply"
reply_arrived() {
	mx GET "/_matrix/client/v3/rooms/$(jq -rn --arg r "$ROOM_ID" '$r|@uri')/messages?dir=b&limit=200" \
		"$PUPPET_TOKEN" |
		jq -e --arg a "$AGENT_MXID" --arg m "$MARKER" \
			'[.chunk[] | select(.sender == $a) | select(.content.body // "" | contains($m))] | length > 0'
}

# Counting predicate for multi-turn tests. reply_arrived uses length > 0,
# which is true the moment the first reply exists — every subsequent turn
# would pass instantly without testing anything. Use this instead.
replies_at_least() {
	local n="$1"
	mx GET "/_matrix/client/v3/rooms/$(jq -rn --arg r "$ROOM_ID" '$r|@uri')/messages?dir=b&limit=200" \
		"$PUPPET_TOKEN" |
		jq -e --arg a "$AGENT_MXID" --arg m "${2:-$MARKER}" --argjson n "$n" \
			'[.chunk[] | select(.sender == $a) | select(.content.body // "" | contains($m))] | length >= $n'
}
wait_for "the agent's reply in the room" "$REPLY_TIMEOUT" reply_arrived

PROMPT_DATE_AFTER="$(date -u +%F)"
grep -Fxq "stub_llm: timeline current_date verified: $PROMPT_DATE_BEFORE timezone: UTC" "$WORKSPACE/stub-llm.log" ||
	grep -Fxq "stub_llm: timeline current_date verified: $PROMPT_DATE_AFTER timezone: UTC" "$WORKSPACE/stub-llm.log" ||
	fail "cold boot: model context did not contain the stored UTC date in its timeline"
printf '\033[1;32mPASS\033[0m — cold boot: the reply crossed Matrix with stored-date timeline context\n' >&2

# The explicit send can reach Matrix before the turn's terminal transaction,
# and local completion only queues async sync. Preserve that terminal fact on
# the surviving bridge before discarding the daemon's only copy; this case
# tests recovery of a completed conversation, not interruption of a live turn.
DM_SESSION_ID="$(sed -E $'s/\x1B\[[0-9;]*[[:alpha:]]//g' "$WORKSPACE/bridge.log" | \
    sed -nE '/Channel bound to session/s/.*session_db_id=([^ ]+).*/\1/p' | head -1)"
[[ "$DM_SESSION_ID" =~ ^[a-z0-9]+$ ]] || fail "could not identify disposable DM session ID"
completed_attempts() {
    local peer="${1:-daemon}"
    sqlite3 -readonly "$WORKSPACE/state-$peer/eidetica.db.cache" \
    "select count(distinct json_extract(cast(r.record_value as text),'\$.attempt_id'))
     from store_state_namespaces n join store_state_records r on n.namespace_id=r.namespace_id
     where n.database_id='$DM_SESSION_ID' and n.store_name='turn_attempts'
     and json_extract(cast(r.record_value as text),'\$.status')='Completed'"
}
# Scope completion to the exact request, not earlier replies or tool results.
completed_request() {
    local session_id="${2-$DM_SESSION_ID}"
    sqlite3 -readonly "$WORKSPACE/state-daemon/eidetica.db.cache" \
    "select count(distinct a.record_key)
     from store_state_namespaces en join store_state_records e on en.namespace_id=e.namespace_id
     join store_state_namespaces an on an.database_id=en.database_id
     join store_state_records a on an.namespace_id=a.namespace_id
     where ('$session_id'='' or en.database_id='$session_id') and en.store_name='entries'
     and an.store_name='turn_attempts'
     and json_extract(cast(e.record_value as text),'\$.content')='$1'
     and json_extract(cast(a.record_value as text),'\$.request_id')=cast(e.record_key as text)
     and json_extract(cast(a.record_value as text),'\$.status')='Completed';" | grep -qx 1
}
first_dm_completed_on_bridge() { [[ "$(completed_attempts bridge)" -eq 1 ]]; }
wait_for "first DM attempt completed and synced to the bridge" 60 first_dm_completed_on_bridge

# Restore the pre-session daemon state while keeping the bridge alive. The
# next message resolves the existing channel session on the bridge, rather
# than creating a new one. It must refresh session sync and exposure so the
# recovered daemon observes and pulls it.
if [[ $THREADS -eq 0 ]]; then
log "restoring daemon pre-session state"
kill -TERM "$DAEMON_PID"
wait_for "daemon to exit before restoring state" 30 sh -c "! kill -0 $DAEMON_PID 2>/dev/null"
retire_pid "$DAEMON_PID"
rm -rf "$WORKSPACE/state-daemon"
cp -a "$DAEMON_PRE_SESSION_STATE" "$WORKSPACE/state-daemon"
spawn daemon-recovered "$CHAZ_BIN" --config "$DAEMON_CONFIG" daemon
DAEMON_PID="$SPAWNED_PID"
wait_for "daemon after state recovery" 120 grep -q "daemon ready" "$WORKSPACE/daemon-recovered.log"

log "sending a turn to the existing channel session after state recovery"
TXN="e2e-$(date +%s%N)"
mx PUT "/_matrix/client/v3/rooms/$(jq -rn --arg r "$ROOM_ID" '$r|@uri')/send/m.room.message/$TXN" \
	"$PUPPET_TOKEN" "$(jq -nc --arg b "existing session after copied state" '{msgtype:"m.text",body:$b}')" >/dev/null
wait_for "recovered daemon to reply through the existing session" "$REPLY_TIMEOUT" replies_at_least 2
grep -q "Daemon registered bridge-exposed session" "$WORKSPACE/daemon-recovered.log" ||
	fail "recovered daemon did not register the re-published existing session"
grep -q "Resolved existing transport channel session" "$BRIDGE_LOG" ||
	fail "bridge did not resolve the pre-existing channel session during recovery"

printf '\033[1;32mPASS\033[0m — copied-state recovery: existing session was re-published, pulled, and answered\n' >&2

# --------------------------------------------------------- restart cases ---
# Case A — restart the bridge mid-conversation
log "Case A: sending third message"
TXN="e2e-$(date +%s%N)"
mx PUT "/_matrix/client/v3/rooms/$(jq -rn --arg r "$ROOM_ID" '$r|@uri')/send/m.room.message/$TXN" \
	"$PUPPET_TOKEN" "$(jq -nc --arg b "second turn" '{msgtype:"m.text",body:$b}')" >/dev/null

log "waiting for the third reply"
wait_for "third reply" "$REPLY_TIMEOUT" replies_at_least 3

log "restarting the bridge"
kill -TERM "$BRIDGE_PID"
wait_for "bridge to exit" 30 sh -c "! kill -0 $BRIDGE_PID 2>/dev/null"
retire_pid "$BRIDGE_PID"

spawn bridge-restarted env RUST_LOG="$BRIDGE_RUST_LOG" "$CHAZ_MATRIX_BIN" --config "$BRIDGE_CONFIG"
BRIDGE_PID="$SPAWNED_PID"
BRIDGE_LOG="$WORKSPACE/bridge-restarted.log"
wait_for "bridge to come back online" 120 grep -q "The client is ready" "$BRIDGE_LOG"

if grep -qi "pending owner approval" "$WORKSPACE/bridge-restarted.log"; then
	fail "bridge asked for re-approval after restart — key persistence regression"
fi

log "Case A: sending fourth message after bridge restart"
TXN="e2e-$(date +%s%N)"
mx PUT "/_matrix/client/v3/rooms/$(jq -rn --arg r "$ROOM_ID" '$r|@uri')/send/m.room.message/$TXN" \
	"$PUPPET_TOKEN" "$(jq -nc --arg b "third turn after bridge restart" '{msgtype:"m.text",body:$b}')" >/dev/null

wait_for "fourth reply" "$REPLY_TIMEOUT" replies_at_least 4
# An explicit send can precede tool-result persistence and the terminal model
# call. This case tests a completed-turn restart, not interruption/recovery.
# Wait on durable attempts, never presentation telemetry or delivered text.
four_dm_completed() { [[ "$(completed_attempts)" -ge 4 ]]; }
wait_for "fourth DM attempt completed before daemon restart" 60 four_dm_completed

# Case B — restart the daemon mid-conversation
log "Case B: restarting the daemon"
kill -TERM "$DAEMON_PID"
wait_for "daemon to exit" 30 sh -c "! kill -0 $DAEMON_PID 2>/dev/null"
retire_pid "$DAEMON_PID"

spawn daemon-restarted "$CHAZ_BIN" --config "$DAEMON_CONFIG" daemon
DAEMON_PID="$SPAWNED_PID"
wait_for "daemon to come back online" 120 grep -q "daemon ready" "$WORKSPACE/daemon-restarted.log"

log "Case B: sending fifth message after daemon restart"
TXN="e2e-$(date +%s%N)"
mx PUT "/_matrix/client/v3/rooms/$(jq -rn --arg r "$ROOM_ID" '$r|@uri')/send/m.room.message/$TXN" \
	"$PUPPET_TOKEN" "$(jq -nc --arg b "fourth turn after daemon restart" '{msgtype:"m.text",body:$b}')" >/dev/null

wait_for "fifth reply" "$REPLY_TIMEOUT" replies_at_least 5

printf '\033[1;32mPASS\033[0m — all restart cases passed (bridge + daemon)\n' >&2

fi

# -------------------------------------------------------- group-room cases ---
# Case 1a — a bare message in a group room is observed, not executed
# Case 2  — an @-mention in a group room is answered
# Case 1b — the `!chaz` prefix is answered without a mention
# Case 3  — a sender outside allow_list is ignored even with the `!chaz` prefix
#
# Each no-wake case is asserted with a barrier rather than a fixed
# wait: send the message that must not be answered, then one that must be, and
# wait for the second to be answered before requiring the first produced
# nothing. Both travel the same path in that order, so the second answer is
# proof the first had its chance. A fixed window instead asserts only that the
# bridge is slower than the window.
#
# The barrier's answer has to be distinguishable from the forbidden one, or the
# assertion fires on whichever landed first and passes for the wrong reason. So
# each pair is asserted on a different observable: the stub's request log for
# the model path, and two different command replies for the `!chaz` path.

log "group room: stranger logging in"
STRANGER_TOKEN="$(mx POST /_matrix/client/v3/login "" "$(jq -nc \
	--arg u stranger --arg p "$STRANGER_PASSWORD" \
	'{type:"m.login.password",identifier:{type:"m.id.user",user:$u},password:$p}')" |
	jq -r '.access_token // empty')"
[[ -n $STRANGER_TOKEN ]] || fail "stranger could not log in"

# The stranger joins before the agent is invited. The bridge treats a room as a
# group room on `joined_members_count() >= 3`, which is its own synced view — so
# the third member has to already be there when the bridge first sees the room.
# Inviting everyone at once instead leaves a race the harness cannot observe,
# and losing it makes the @-mention case pass as a direct chat.
GROUP_ROOM_ID="$(mx POST /_matrix/client/v3/createRoom "$PUPPET_TOKEN" "$(jq -nc \
	--arg stranger "$STRANGER_MXID" \
	'{preset:"trusted_private_chat",invite:[$stranger]}')" |
	jq -r '.room_id // empty')"
[[ -n $GROUP_ROOM_ID ]] || fail "could not create group room"
log "group room: $GROUP_ROOM_ID"

GROUP_URI="$(jq -rn --arg r "$GROUP_ROOM_ID" '$r|@uri')"

mx POST "/_matrix/client/v3/rooms/$GROUP_URI/join" "$STRANGER_TOKEN" "" >/dev/null

group_member_joined() {
	mx GET "/_matrix/client/v3/rooms/$GROUP_URI/joined_members" "$PUPPET_TOKEN" |
		jq -e --arg u "$1" '.joined | has($u)'
}
wait_for "the stranger to join the group room" 90 group_member_joined "$STRANGER_MXID"

# Count model turns, not the follow-up requests within a tool-using turn.
stub_requests() { grep -c '^stub_llm: turn:' "$WORKSPACE/stub-llm.log" || true; }

join_cutoff_count() {
	sed -E $'s/\x1B\\[[0-9;]*[[:alpha:]]//g' "$BRIDGE_LOG" |
		awk -v room="$1" '/Matrix join cutoff ready/ {
			for (i=1; i<=NF; i++) if ($i == "room_id=" room || $i == "room_id=\"" room "\"") n++
		} END { print n+0 }'
}
join_cutoff_advanced() { [[ "$(join_cutoff_count "$1")" -gt "$2" ]]; }

# Pre-join messages must not become context or wake the model.
TURNS_BEFORE="$(stub_requests)"
PRECLEAR_BODY="history before the clear marker"
TXN="e2e-$(date +%s%N)"
mx PUT "/_matrix/client/v3/rooms/$GROUP_URI/send/m.room.message/$TXN" \
    "$PUPPET_TOKEN" "$(jq -nc --arg b "$PRECLEAR_BODY" '{msgtype:"m.text",body:$b}')" >/dev/null
TXN="e2e-$(date +%s%N)"
mx PUT "/_matrix/client/v3/rooms/$GROUP_URI/send/m.room.message/$TXN" \
    "$PUPPET_TOKEN" '{"msgtype":"m.text","body":"!chaz clear"}' >/dev/null
PREJOIN_BODY="history before the agent joined"
TXN="e2e-$(date +%s%N)"
PREJOIN_EVENT="$(mx PUT "/_matrix/client/v3/rooms/$GROUP_URI/send/m.room.message/$TXN" \
	"$PUPPET_TOKEN" "$(jq -nc --arg a "$AGENT_MXID" --arg b "$PREJOIN_BODY" \
		'{msgtype:"m.text",body:$b} + {"m.mentions":{user_ids:[$a]}}')" | jq -er '.event_id | strings | select(length > 0)')" ||
	fail "could not send the pre-join mention"

if [[ $THREADS -eq 0 ]]; then
	# Save the actual server event, but do not arm replay during the join.
	mx GET "/_matrix/client/v3/rooms/$GROUP_URI/event/$(jq -rn --arg id "$PREJOIN_EVENT" '$id|@uri')" "$PUPPET_TOKEN" |
		jq -ce --arg id "$PREJOIN_EVENT" --arg room "$GROUP_ROOM_ID" '
			select(.event_id == $id and .type == "m.room.message") | {room:$room, events:[del(.room_id)]}' \
		>"$WORKSPACE/prejoin-event.json" || fail "could not save the pre-join mention for replay"
fi

# The bridge auto-joins when invited by a user in its allow_list.
mx POST "/_matrix/client/v3/rooms/$GROUP_URI/invite" "$PUPPET_TOKEN" \
	"$(jq -nc --arg a "$AGENT_MXID" '{user_id:$a}')" >/dev/null
wait_for "the agent to join the group room" 90 group_member_joined "$AGENT_MXID"
wait_for "group room join cutoff" 90 join_cutoff_advanced "$GROUP_ROOM_ID" 0

# Count what the agent actually said in the group room. Restricted to
# `m.room.message`: /messages returns state events too, and the agent's own
# join is one of them, so a sender-only filter is already true before the agent
# has said anything at all.
group_agent_said() {
	mx GET "/_matrix/client/v3/rooms/$GROUP_URI/messages?dir=b&limit=200" \
		"$PUPPET_TOKEN" |
		jq --arg a "$AGENT_MXID" --arg s "$1" \
			'[.chunk[]
			  | select(.type == "m.room.message")
			  | select(.sender == $a)
			  | select(.content.body // "" | contains($s))] | length'
}

# `group_agent_said` returns empty if the request fails, and an empty string is
# 0 to `-gt`. Require a number before comparing, so a broken request reads as
# "not yet" rather than as a passing negative assertion.
group_said_count_is() {
	local got
	got="$(group_agent_said "$1")"
	[[ $got =~ ^[0-9]+$ ]] || fail "could not count agent messages in the group room"
	[[ $got -eq $2 ]] || fail "$3 (expected $2 matching messages, found $got)"
}

group_said_at_least() {
	local got
	got="$(group_agent_said "$1")"
	[[ $got =~ ^[0-9]+$ ]] && [[ $got -ge $2 ]]
}

group_send() {
	local token="$1" body="$2"
	TXN="e2e-$(date +%s%N)"
	mx PUT "/_matrix/client/v3/rooms/$GROUP_URI/send/m.room.message/$TXN" \
		"$token" "$body" >/dev/null
}

# Both `!chaz` commands used below are answered by the bridge itself, so their
# replies do not depend on the daemon or the stub, and each reply carries a
# string the other does not.
BACKENDS_MARKER="Known Models"
HELP_MARKER="chaz commands"

MENTION_BODY="mentioning the agent"
BARE_BODY="bare message with no prefix and no mention"

# The bridge writes a line for every message it drops for not being addressed
# to it. That line is the observable for a message that must not wake: the
# absence of a reply is not, because absence is also what a reply that has not
# arrived yet looks like, and it stays true with the gate deleted.
gate_drops() { grep -Ec "Unbound Matrix room observation ignored|Recorded unaddressed Matrix observation" "$BRIDGE_LOG" || true; }
gate_dropped_more_than() { [[ "$(gate_drops)" -gt "$1" ]]; }

if [[ $THREADS -eq 0 ]]; then
# Case 1a + Case 2 — the bare message must not wake; the mention does.
#
# The bare message is asserted on the bridge's drop line, and waiting for it
# also orders the pair: the mention is not sent until the bridge has finished
# with the message before it. The bridge decides this per event, before
# anything crosses into a session, so neither the assertion nor the ordering
# depends on how the daemon batches the turns it is handed.
#
# The turn count is the second half of the pair, and it is what catches a drop
# that is logged but not performed. Counting requests rather than replies in
# the room is deliberate: every reply this stub sends is the same string, so a
# wrongly sent first reply reads exactly like the mention's.
log "Case 1a: bare message in the group room (no wake)"
DROPS_BEFORE="$(gate_drops)"
# The proxy prepends the saved mention to the live bare message's /sync
# timeline. No other group-room events are sent between readiness and this one.
mv "$WORKSPACE/prejoin-event.json" "$WORKSPACE/clear-replay.json"
group_send "$PUPPET_TOKEN" \
	"$(jq -nc --arg b "$BARE_BODY" '{msgtype:"m.text",body:$b}')"
wait_for "sync proxy to replay the exact pre-join event $PREJOIN_EVENT" 60 \
	grep -Fxq -- "replayed: $PREJOIN_EVENT" "$WORKSPACE/duplicate-sync.log"
wait_for "the bridge to drop the bare group message as unaddressed" 60 \
	gate_dropped_more_than "$DROPS_BEFORE"

log "Case 2: @-mention in the group room (must be answered)"
group_send "$PUPPET_TOKEN" "$(jq -nc --arg a "$AGENT_MXID" --arg b "$MENTION_BODY" \
	'{msgtype:"m.text",body:$b} + {"m.mentions":{user_ids:[$a]}}')"

mention_reached_the_model() {
	grep '^stub_llm: turn:' "$WORKSPACE/stub-llm.log" | grep -F "$MENTION_BODY" >/dev/null
}
wait_for "the mention to reach the model" "$REPLY_TIMEOUT" mention_reached_the_model
wait_for "the mention reply in the group room" "$REPLY_TIMEOUT" \
	group_said_at_least "$MARKER" 1

GROUP_TURNS="$(grep '^stub_llm: turn:' "$WORKSPACE/stub-llm.log" |
	grep -cF "$BARE_BODY" || true)"
PREJOIN_TURNS="$(grep '^stub_llm: turn:' "$WORKSPACE/stub-llm.log" |
	grep -cF "$PREJOIN_BODY" || true)"
[[ $PREJOIN_TURNS -eq 0 ]] || fail "the replayed pre-join mention reached the model ($PREJOIN_TURNS turns)"
if grep '^stub_llm: turn:' "$WORKSPACE/stub-llm.log" | grep -qF "$PRECLEAR_BODY"; then
    fail "history before !chaz clear reached the model"
fi
[[ "$(stub_requests)" -eq $((TURNS_BEFORE + 1)) ]] || fail "history triggered an extra model turn"

[[ $GROUP_TURNS -eq 1 ]] || fail "unaddressed observation missing from the mention context (found $GROUP_TURNS)"

# This room is now attached. Unaddressed speech becomes shared context but
# must not wake a model. A later mention is its causal barrier.
TURNS_BEFORE="$(stub_requests)"
DROPS_BEFORE="$(gate_drops)"
group_send "$PUPPET_TOKEN" '{"msgtype":"m.text","body":"observed after attachment"}'
wait_for "bare message recorded without wake" 60 gate_dropped_more_than "$DROPS_BEFORE"
[[ "$(stub_requests)" -eq "$TURNS_BEFORE" ]] || fail "observation started a model turn"
group_send "$PUPPET_TOKEN" "$(jq -nc --arg a "$AGENT_MXID" \
    '{msgtype:"m.text",body:"observation barrier"} + {"m.mentions":{user_ids:[$a]}}')"
wait_for "observation visible in next turn" "$REPLY_TIMEOUT" \
    sh -c "grep '^stub_llm: turn:' '$WORKSPACE/stub-llm.log' | grep -qF 'observed after attachment'"
[[ "$(stub_requests)" -eq $((TURNS_BEFORE + 1)) ]] || fail "observation triggered extra turns"
wait_for "second explicit send" "$REPLY_TIMEOUT" group_said_at_least "$MARKER" 2

# A normal Matrix-origin final is now the room reply; the next turn uses the
# explicit send tool and its later final must not produce a duplicate post.
GROUP_BEFORE="$(group_agent_said "$MARKER")"
group_send "$PUPPET_TOKEN" "$(jq -nc --arg a "$AGENT_MXID" \
    '{msgtype:"m.text",body:"local final test"} + {"m.mentions":{user_ids:[$a]}}')"
wait_for "normal final posted to Matrix" "$REPLY_TIMEOUT" \
    group_said_at_least "$MARKER" "$((GROUP_BEFORE + 1))"
group_said_count_is "$MARKER" "$((GROUP_BEFORE + 1))" "normal final posted twice"
group_send "$PUPPET_TOKEN" "$(jq -nc --arg a "$AGENT_MXID" \
    '{msgtype:"m.text",body:"barrier after local final"} + {"m.mentions":{user_ids:[$a]}}')"
wait_for "explicit send after normal final" "$REPLY_TIMEOUT" \
    group_said_at_least "$MARKER" "$((GROUP_BEFORE + 2))"
group_said_count_is "$MARKER" "$((GROUP_BEFORE + 2))" "explicit send final posted twice"

# Case 1b — the `!chaz` prefix is answered without a mention.
log "Case 1b: !chaz command in the group room (must be answered)"
group_send "$PUPPET_TOKEN" "$(jq -nc '{msgtype:"m.text",body:"!chaz backends"}')"
wait_for "the !chaz reply in the group room" "$REPLY_TIMEOUT" \
	group_said_at_least "$BACKENDS_MARKER" 1

# Case 3 — allow_list rejection. The stranger uses the `!chaz` prefix on
# purpose: the prefix takes the command path rather than Case 1a's
# observation-only path, leaving allow_list as the only thing that can produce
# silence. A bare message here would be dropped by the addressing gate, and the
# case would still pass with allow_list deleted entirely.
log "Case 3: stranger sends !chaz (must be ignored — not in allow_list)"
group_send "$STRANGER_TOKEN" "$(jq -nc '{msgtype:"m.text",body:"!chaz backends"}')"
group_send "$PUPPET_TOKEN" "$(jq -nc '{msgtype:"m.text",body:"!chaz help"}')"
wait_for "the !chaz help reply in the group room" "$REPLY_TIMEOUT" \
	group_said_at_least "$HELP_MARKER" 1
group_said_count_is "$BACKENDS_MARKER" 1 \
	"bridge answered a sender outside allow_list"

printf '\033[1;32mPASS\033[0m — group room cases passed (bare observed without wake, !chaz prefix, @-mention, allow_list rejection)\n' >&2

# An unauthorized sender cannot enable the new mode; a valid sender waits for
# the daemon's synced receipt. The local-only case is followed by an addressed
# reply barrier so no outbound event can hide behind an arbitrary sleep.
log "participation: reject unauthorized toggle"
group_send "$STRANGER_TOKEN" '{"msgtype":"m.text","body":"!chaz participation on"}'
group_send "$PUPPET_TOKEN" '{"msgtype":"m.text","body":"!chaz participation status"}'
wait_for "default-off participation status" 60 group_said_at_least "Matrix participation: off" 1
group_said_count_is "Matrix participation: on" 0 "unauthorized toggle enabled participation"
log "participation: enable with executor receipt"
group_send "$PUPPET_TOKEN" '{"msgtype":"m.text","body":"!chaz participation on"}'
wait_for "executor-confirmed participation" 90 group_said_at_least "Matrix participation: on" 1
PARTICIPATION_TURNS="$(stub_requests)"
PARTICIPATION_REPLIES="$(group_agent_said "$MARKER")"
PARTICIPATION_OUTBOUND="$(group_agent_said "")"
group_send "$PUPPET_TOKEN" '{"msgtype":"m.text","body":"participation local-only test"}'
wait_for "ambient terminal no_reply reached model" "$REPLY_TIMEOUT" \
    grep -q "stub_llm: participation terminal no_reply" "$WORKSPACE/stub-llm.log"
# The following explicit send is a barrier: the daemon serializes turns per session.
group_send "$PUPPET_TOKEN" '{"msgtype":"m.text","body":"participation reply test"}'
wait_for "participating explicit send" "$REPLY_TIMEOUT" \
    group_said_at_least "$MARKER" "$((PARTICIPATION_REPLIES + 1))"
[[ "$(stub_requests)" -eq $((PARTICIPATION_TURNS + 2)) ]] || fail "participation did not produce exactly two model requests"
group_said_count_is "$MARKER" "$((PARTICIPATION_REPLIES + 1))" "terminal no_reply emitted a room reply"
group_said_count_is "" "$((PARTICIPATION_OUTBOUND + 1))" "terminal no_reply or tool audit leaked an outbound event"
# No tool call: the ordinary final itself must be queued for room delivery.
group_send "$PUPPET_TOKEN" '{"msgtype":"m.text","body":"participation auto-final test"}'
wait_for "ambient ordinary final posted" "$REPLY_TIMEOUT" \
    group_said_at_least "$MARKER" "$((PARTICIPATION_REPLIES + 2))"
[[ "$(stub_requests)" -eq $((PARTICIPATION_TURNS + 3)) ]] || fail "ambient ordinary final triggered extra model turns"
group_said_count_is "$MARKER" "$((PARTICIPATION_REPLIES + 2))" "ambient ordinary final posted twice"
group_said_count_is "" "$((PARTICIPATION_OUTBOUND + 2))" "ambient ordinary final leaked another outbound event"
log "participation: restart executor and confirm synced policy persists"
kill -TERM "$DAEMON_PID"
wait_for "daemon exit with participation enabled" 30 sh -c "! kill -0 $DAEMON_PID 2>/dev/null"
retire_pid "$DAEMON_PID"
spawn daemon-participation "$CHAZ_BIN" --config "$DAEMON_CONFIG" daemon
DAEMON_PID="$SPAWNED_PID"
wait_for "daemon restart with participation enabled" 120 grep -q "daemon ready" "$WORKSPACE/daemon-participation.log"
group_send "$PUPPET_TOKEN" '{"msgtype":"m.text","body":"participation after restart"}'
wait_for "reply with persisted participation after restart" "$REPLY_TIMEOUT" \
    group_said_at_least "$MARKER" "$((PARTICIPATION_REPLIES + 3))"
[[ "$(stub_requests)" -eq $((PARTICIPATION_TURNS + 4)) ]] || fail "restart participation request count changed"
group_said_count_is "$MARKER" "$((PARTICIPATION_REPLIES + 3))" "restart turn posted twice"
group_send "$PUPPET_TOKEN" '{"msgtype":"m.text","body":"!chaz participation off"}'
wait_for "participation disabled" 60 group_said_at_least "Matrix participation: off" 2
DROPS_BEFORE="$(gate_drops)"
group_send "$PUPPET_TOKEN" '{"msgtype":"m.text","body":"bare again after participation off"}'
wait_for "default address gate restored" 60 gate_dropped_more_than "$DROPS_BEFORE"
printf '\033[1;32mPASS\033[0m — opt-in group participation: terminal no_reply, ordinary final reply, explicit send without duplicate, authorization and off\n' >&2

# -------------------------------------------------------- ReAct case ---
# The stub calls compact, validates its result, explicitly sends a room reply,
# then returns a distinct local final after the send result. A compact-only
# Matrix-origin turn would instead auto-post its final; compact is not a send.
# Both real results and durable completion are required before the next turn.
#
# The trigger is the message body, not a request counter: a counter would hand
# the tool call to the first turn of the run, which is the cold-boot case, and
# leave this assertion matching a log line written before this case ran.

log "ReAct case: sending message to trigger tool-call cycle"
REACT_SEND_MARKER="$MARKER react-send"
REACT_LOCAL_FINAL="$MARKER react-local-final"
TXN="e2e-$(date +%s%N)"
mx PUT "/_matrix/client/v3/rooms/$(jq -rn --arg r "$ROOM_ID" '$r|@uri')/send/m.room.message/$TXN" \
	"$PUPPET_TOKEN" "$(jq -nc '{msgtype:"m.text",body:"react test"}')" >/dev/null

wait_for "current ReAct compact result" "$REPLY_TIMEOUT" \
	grep -q "stub_llm: compact: matched current result" "$WORKSPACE/stub-llm.log"
# A prior send result is not evidence for this turn, and a model reply can
# precede its terminal transaction. Do not enqueue the next fixture early.
wait_for "ReAct compact attempt completed" 60 completed_request "react test"
grep -q "stub_llm: ReAct: explicit send completed, returning local final" "$WORKSPACE/stub-llm.log" ||
    fail "ReAct explicit send did not complete"
[[ "$(sqlite3 -readonly "$WORKSPACE/state-daemon/eidetica.db.cache" \
    "select count(distinct r.record_key)
     from store_state_namespaces n join store_state_records r on n.namespace_id=r.namespace_id
     where n.database_id='$DM_SESSION_ID' and n.store_name='entries'
     and json_extract(cast(r.record_value as text),'\$.entry_type')='Message'
     and json_extract(cast(r.record_value as text),'\$.content')='$REACT_LOCAL_FINAL';")" == 1 ]] ||
    fail "ReAct local final was not persisted locally"
# Check room non-delivery only after the next turn's reply crosses the bridge.

# --------------------------------------------------- twelve-round ReAct case ---
# Reuse the direct room after the compact case: its historical tool result must
# not count as a result for this new turn. A distinct terminal reply cannot be
# satisfied by any earlier canned reply or a premature no-tools summary.
log "Twelve-round ReAct case: requesting twelve native calculate calls"
TXN="e2e-$(date +%s%N)"
mx PUT "/_matrix/client/v3/rooms/$(jq -rn --arg r "$ROOM_ID" '$r|@uri')/send/m.room.message/$TXN" \
	"$PUPPET_TOKEN" "$(jq -nc '{msgtype:"m.text",body:"native tools twelve rounds"}')" >/dev/null

MULTI_ROUND_MARKER="$MARKER twelve-round-complete"
multi_round_reply_arrived() {
	mx GET "/_matrix/client/v3/rooms/$(jq -rn --arg r "$ROOM_ID" '$r|@uri')/messages?dir=b&limit=200" \
		"$PUPPET_TOKEN" |
		jq -e --arg a "$AGENT_MXID" --arg m "$MULTI_ROUND_MARKER" \
			'[.chunk[] | select(.type == "m.room.message" and .sender == $a and .content.body == $m)] | length == 1'
}
wait_for "twelve-round terminal reply" "$REPLY_TIMEOUT" multi_round_reply_arrived
for round in $(seq 0 12); do
	grep -qF "stub_llm: twelve-round: validated $round results; calculate offered" "$WORKSPACE/stub-llm.log" ||
		fail "twelve-round case did not validate round $round with native tools still offered"
done
if grep -F "stub_llm: twelve-round: FAIL:" "$WORKSPACE/stub-llm.log" >&2; then
	fail "twelve-round stub rejected call/result history or withdrawn tools"
fi
wait_for "twelve-round durable completion" 60 completed_request "native tools twelve rounds"
# Retain the exact downstream delivery assertion for later verification.
mx GET "/_matrix/client/v3/rooms/$(jq -rn --arg r "$ROOM_ID" '$r|@uri')/messages?dir=b&limit=200" \
    "$PUPPET_TOKEN" >"$WORKSPACE/twelve-round-matrix.json"
# This later reply is a causal delivery barrier in the same session/binding:
# async sync cannot let a missing or delayed earlier post pass a negative check.
jq -e --arg a "$AGENT_MXID" --arg m "$REACT_LOCAL_FINAL" \
    '[.chunk[] | select(.type == "m.room.message" and .sender == $a and .content.body == $m)] | length == 0' \
    "$WORKSPACE/twelve-round-matrix.json" >/dev/null ||
    fail "ReAct local final leaked to the Matrix room"
jq -e --arg a "$AGENT_MXID" --arg m "$REACT_SEND_MARKER" \
    '[.chunk[] | select(.type == "m.room.message" and .sender == $a and .content.body == $m)] | length == 1' \
    "$WORKSPACE/twelve-round-matrix.json" >/dev/null ||
    fail "ReAct explicit send did not reach Matrix exactly once"
printf '\033[1;32mPASS\033[0m — ReAct: compact and explicit send completed; distinct final persisted locally, never posted\n' >&2
printf '\033[1;32mPASS\033[0m — twelve-round ReAct: all 12 real results matched, native tools stayed offered, terminal reply crossed Matrix\n' >&2

# ------------------------------------------------------ encrypted cases ---
# An encrypted DM driven by e2ee_probe, a real Olm/Megolm client. The puppet's
# probe device is cross-signed, like a device verified in Element. A second
# puppet device is left unsigned: the bridge must withhold room keys from it
# and must not act on what it sends. Each probe device keeps its own store.
#
# Case E1 — a plain message is decrypted, answered, and the answer is encrypted
# Case E2 — a `!chaz` command in the encrypted room is answered
# Case E3 — the unsigned device gets the reply's key withheld as unverified
# Case E4 — a message from the unsigned device is not decrypted or answered
# Case E5 — after a bridge restart the device and keys are unchanged, and the
#           encrypted room still works
# Case E6 — the server never saw a plaintext message from the bridge there
probe() { "$E2EE_PROBE_BIN" "$@" 2>>"$WORKSPACE/probe.log"; }
SIGNED_DIR="$WORKSPACE/probe-signed"
UNSIGNED_DIR="$WORKSPACE/probe-unsigned"

log "encrypted: logging in a cross-signed puppet device"
probe --dir "$SIGNED_DIR" login --homeserver "$HOMESERVER" --user puppet \
	--password "$PUPPET_PASSWORD" >/dev/null ||
	fail "cross-signed probe login failed (see $WORKSPACE/probe.log)"
E2EE_ROOM="$(probe --dir "$SIGNED_DIR" create-dm --invite "$AGENT_MXID")" ||
	fail "could not create the encrypted room (see $WORKSPACE/probe.log)"
log "encrypted room: $E2EE_ROOM"
probe --dir "$SIGNED_DIR" wait-joined --room "$E2EE_ROOM" --user "$AGENT_MXID" --timeout 90 ||
	fail "the agent did not join the encrypted room"

# The first message in a room's session is always answered when the room is a
# DM, so it has to be the one carrying the prompt.
log "Case E1: plain message in the encrypted room"
probe --dir "$SIGNED_DIR" send --room "$E2EE_ROOM" --body "encrypted ping" >/dev/null ||
	fail "could not send the encrypted message (see $WORKSPACE/probe.log)"
probe --dir "$SIGNED_DIR" expect --room "$E2EE_ROOM" --sender "$AGENT_MXID" \
	--contains "$MARKER" --timeout "$REPLY_TIMEOUT" >/dev/null ||
	fail "no decryptable encrypted reply to the plain message (see $WORKSPACE/probe.log, $BRIDGE_LOG)"

log "Case E2: !chaz command in the encrypted room"
probe --dir "$SIGNED_DIR" send --room "$E2EE_ROOM" --body "!chaz backends" >/dev/null ||
	fail "could not send the encrypted command"
probe --dir "$SIGNED_DIR" expect --room "$E2EE_ROOM" --sender "$AGENT_MXID" \
	--contains "$BACKENDS_MARKER" --timeout "$REPLY_TIMEOUT" >/dev/null ||
	fail "no decryptable encrypted reply to the command (see $WORKSPACE/probe.log)"

log "Case E3: an unsigned puppet device is refused the reply's key"
probe --dir "$UNSIGNED_DIR" login --homeserver "$HOMESERVER" --user puppet \
	--password "$PUPPET_PASSWORD" --unsigned >/dev/null ||
	fail "unsigned probe login failed (see $WORKSPACE/probe.log)"
probe --dir "$SIGNED_DIR" send --room "$E2EE_ROOM" --body "!chaz help" >/dev/null ||
	fail "could not send the encrypted help command"
SIGNED_SAW="$(probe --dir "$SIGNED_DIR" expect --room "$E2EE_ROOM" --sender "$AGENT_MXID" \
	--contains "$HELP_MARKER" --timeout "$REPLY_TIMEOUT")" ||
	fail "the cross-signed device could not read the reply (see $WORKSPACE/probe.log)"
UNSIGNED_SAW="$(probe --dir "$UNSIGNED_DIR" expect --room "$E2EE_ROOM" --sender "$AGENT_MXID" \
	--withheld --timeout "$REPLY_TIMEOUT")" ||
	fail "the unsigned device was not refused the reply's key (see $WORKSPACE/probe.log)"
[[ $SIGNED_SAW == "$UNSIGNED_SAW" ]] ||
	fail "the devices judged different replies ($SIGNED_SAW vs $UNSIGNED_SAW)"

log "Case E4: a message from the unsigned device is not acted on"
UNSIGNED_EVENT="$(probe --dir "$UNSIGNED_DIR" send --room "$E2EE_ROOM" --body "!chaz backends")" ||
	fail "the unsigned device could not send"
# The log is coloured, so match the event id as a fixed string on the line.
reported_undecryptable() {
	grep "Could not decrypt a message" "$BRIDGE_LOG" | grep -qF "$UNSIGNED_EVENT"
}
wait_for "the bridge to report the undecryptable message" "$REPLY_TIMEOUT" reported_undecryptable
# Barrier: a later message from the signed device is answered, so the unsigned
# one had its chance first. The reply must be to this message, not a stray
# `backends` reply to the unsigned one.
probe --dir "$SIGNED_DIR" send --room "$E2EE_ROOM" --body "!chaz help" >/dev/null
probe --dir "$SIGNED_DIR" expect --room "$E2EE_ROOM" --sender "$AGENT_MXID" \
	--contains "$HELP_MARKER" --timeout "$REPLY_TIMEOUT" >/dev/null ||
	fail "barrier reply after the unsigned message never arrived"
[[ $(probe --dir "$SIGNED_DIR" wire --room "$E2EE_ROOM" --sender "$AGENT_MXID") -eq 4 ]] ||
	fail "the bridge answered the unsigned device's message (expected exactly 4 replies)"

log "Case E5: bridge restart keeps the encrypted device"
DEVICE_BEFORE="$(jq -r '.user_session.device_id' "$LOGIN_STATE_DIR/session")"
kill -TERM "$BRIDGE_PID"
wait_for "bridge to exit" 30 sh -c "! kill -0 $BRIDGE_PID 2>/dev/null"
retire_pid "$BRIDGE_PID"
spawn bridge-encrypted-restart env RUST_LOG="$BRIDGE_RUST_LOG" "$CHAZ_MATRIX_BIN" --config "$BRIDGE_CONFIG"
BRIDGE_PID="$SPAWNED_PID"
BRIDGE_LOG="$WORKSPACE/bridge-encrypted-restart.log"
wait_for "bridge to come back online" 120 grep -q "The client is ready" "$BRIDGE_LOG"
[[ $(jq -r '.user_session.device_id' "$LOGIN_STATE_DIR/session") == "$DEVICE_BEFORE" ]] ||
	fail "the bridge came back as a different device"
[[ $(jq -r '.client_session.device_ed25519_key' "$LOGIN_STATE_DIR/session") == "$AGENT_DEVICE_KEY" ]] ||
	fail "the bridge's device key changed across restart"
! grep -q "Creating a cross-signing identity" "$BRIDGE_LOG" ||
	fail "the bridge re-created its cross-signing identity on restart"
probe --dir "$SIGNED_DIR" send --room "$E2EE_ROOM" --body "encrypted after restart" >/dev/null
probe --dir "$SIGNED_DIR" expect --room "$E2EE_ROOM" --sender "$AGENT_MXID" \
	--contains "$MARKER" --timeout "$REPLY_TIMEOUT" >/dev/null ||
	fail "no decryptable reply after the bridge restart (see $WORKSPACE/probe.log, $BRIDGE_LOG)"

log "Case E6: nothing from the bridge reached the server in plaintext"
ENCRYPTED_REPLIES="$(probe --dir "$SIGNED_DIR" wire --room "$E2EE_ROOM" --sender "$AGENT_MXID")" ||
	fail "the bridge sent a plaintext message into the encrypted room (see $WORKSPACE/probe.log)"
[[ $ENCRYPTED_REPLIES -eq 5 ]] ||
	fail "expected 5 encrypted replies from the bridge, found $ENCRYPTED_REPLIES"

printf '\033[1;32mPASS\033[0m — encrypted cases passed (plain message, command, withheld unsigned device, ignored unsigned sender, restart, on-wire encryption)\n' >&2

# --------------------------------------------- pinned scheduled E2EE turns ---
# Keep E1–E6 and the plaintext DM counts unchanged. The agent creates real
# bounded schedules in this already-attached encrypted session via schedule_add.
# The retired pinned row plus the persisted terminal Message proves execution
# reached its final write; a later distinguishable encrypted reply is a barrier.
scheduled_completed() {
    local mode="$1"
    sqlite3 "$WORKSPACE/state-daemon/eidetica.db.cache" \
    "select count(distinct e.record_key)
     from store_state_namespaces fn join store_state_records f on fn.namespace_id=f.namespace_id
     join store_state_namespaces en on en.database_id=json_extract(cast(f.record_value as text),'\$.target.session_db_id')
     join store_state_records e on en.namespace_id=e.namespace_id
     where fn.store_name='schedules' and en.store_name='entries'
     and json_extract(cast(f.record_value as text),'\$.id')='e2ee-$mode'
     and json_extract(cast(f.record_value as text),'\$.target.kind')='pinned'
     and json_extract(cast(f.record_value as text),'\$.prompt')='$MARKER-scheduled-$mode'
     and json_extract(cast(f.record_value as text),'\$.enabled')=0
     and json_extract(cast(f.record_value as text),'\$.fire_count')=1
     and json_extract(cast(e.record_value as text),'\$.entry_type')='Message'
     and json_extract(cast(e.record_value as text),'\$.sender')='chaz'
     and json_extract(cast(e.record_value as text),'\$.routing') is null
     and json_extract(cast(e.record_value as text),'\$.content')='$MARKER-scheduled-$mode-final';" |
        grep -qx 1
}
for mode in send silent; do
    log "scheduled E2EE: pinned $mode turn"
    probe --dir "$SIGNED_DIR" send --room "$E2EE_ROOM" \
        --body "create pinned schedule $mode" >/dev/null
    probe --dir "$SIGNED_DIR" expect --room "$E2EE_ROOM" --sender "$AGENT_MXID" \
        --contains "$MARKER-schedule-$mode-created" --timeout "$REPLY_TIMEOUT" >/dev/null ||
        fail "pinned $mode schedule was not created"
    if [[ $mode == send ]]; then
        probe --dir "$SIGNED_DIR" expect --room "$E2EE_ROOM" --sender "$AGENT_MXID" \
            --contains "$MARKER-scheduled-post" --timeout "$REPLY_TIMEOUT" >/dev/null ||
            fail "scheduled explicit send did not arrive as a decryptable encrypted post"
    fi
    wait_for "successful pinned $mode fire and persisted local final" "$REPLY_TIMEOUT" \
        scheduled_completed "$mode"
    probe --dir "$SIGNED_DIR" send --room "$E2EE_ROOM" --body "!chaz backends" >/dev/null
    probe --dir "$SIGNED_DIR" expect --room "$E2EE_ROOM" --sender "$AGENT_MXID" \
        --contains "$BACKENDS_MARKER" --timeout "$REPLY_TIMEOUT" >/dev/null ||
        fail "encrypted barrier after scheduled $mode turn never arrived"
    # Baseline 5 from E6, then creation + explicit send + barrier; the silent
    # schedule adds only its creation reply and barrier, never its normal final.
    expected=8
    [[ $mode == silent ]] && expected=10
    actual="$(probe --dir "$SIGNED_DIR" wire --room "$E2EE_ROOM" --sender "$AGENT_MXID")" ||
        fail "scheduled $mode phase leaked plaintext"
    [[ $actual -eq $expected ]] ||
        fail "scheduled $mode phase expected $expected encrypted posts, found $actual"
done
printf '\033[1;32mPASS\033[0m — pinned scheduled E2EE: explicit send posts exactly once; both normal finals local; no-send zero posts after completion/barrier\n' >&2

# Reuse the verified puppet, but keep this room's wire count independent of
# the text and schedule tests. The image request is a reply, not the root.
log "native image: exact encrypted thread root and private generator output"
IMAGE_ROOM="$(probe --dir "$SIGNED_DIR" create-dm --invite "$AGENT_MXID")"
probe --dir "$SIGNED_DIR" wait-joined --room "$IMAGE_ROOM" --user "$AGENT_MXID" --timeout 90
probe --dir "$SIGNED_DIR" send --room "$IMAGE_ROOM" --body '!chaz room mode threaded-sessions' >/dev/null
probe --dir "$SIGNED_DIR" expect --room "$IMAGE_ROOM" --sender "$AGENT_MXID" \
	--contains 'Room mode set to' --timeout "$REPLY_TIMEOUT" >/dev/null
IMAGE_ROOT="$(probe --dir "$SIGNED_DIR" send --room "$IMAGE_ROOM" --body 'native image thread opener')"
probe --dir "$SIGNED_DIR" expect --room "$IMAGE_ROOM" --sender "$AGENT_MXID" \
	--contains "$MARKER" --timeout "$REPLY_TIMEOUT" >/dev/null
send_image_prompt() {
	probe --dir "$SIGNED_DIR" send --room "$IMAGE_ROOM" --thread-root "$IMAGE_ROOT" \
		--body "matrix png fixture $1"
}
IMAGE_INPUT="$(send_image_prompt good)"
[[ $IMAGE_INPUT != "$IMAGE_ROOT" ]] || fail "image fixture did not send a distinct continuation"
probe --dir "$SIGNED_DIR" expect --room "$IMAGE_ROOM" --sender "$AGENT_MXID" \
	--thread-root "$IMAGE_ROOT" --image "$WORKSPACE/sample.png" --timeout "$REPLY_TIMEOUT" |
	tee "$WORKSPACE/native-image.txt"
[[ $(probe --dir "$SIGNED_DIR" wire --room "$IMAGE_ROOM" --sender "$AGENT_MXID") -eq 3 ]] ||
	fail "expected mode notice, root reply, and exactly one encrypted native image"
wait_for "good image turn completed" "$REPLY_TIMEOUT" completed_request 'matrix png fixture good' ''

# Pause only this fixture bridge after it has recorded the inbound turn but
# before the generator completes. The staged UUID file is complete when the
# *model* sees the queued tool result. No production hook or arbitrary delay.
image_wire_count=3
for mode in missing mismatch stale; do
	log "native image refusal: $mode"
	find "$WORKSPACE/image-handoff" -maxdepth 1 -type f -delete
	send_image_prompt "$mode" >/dev/null
	wait_for "generator reached $mode barrier" "$REPLY_TIMEOUT" test -f "$WORKSPACE/$mode.generator-ready"
	if [[ $mode == stale ]]; then
		kill -TERM "$BRIDGE_PID"
		wait_for "bridge to exit" 30 sh -c "! kill -0 $BRIDGE_PID 2>/dev/null"
		retire_pid "$BRIDGE_PID"
		spawn bridge-image-restart env RUST_LOG="$BRIDGE_RUST_LOG" "$CHAZ_MATRIX_BIN" --config "$BRIDGE_CONFIG"
		BRIDGE_PID="$SPAWNED_PID"
		BRIDGE_LOG="$WORKSPACE/bridge-image-restart.log"
		wait_for "bridge replacement route" 120 grep -q 'The client is ready' "$BRIDGE_LOG"
	else
		PAUSED_BRIDGE="$BRIDGE_PID"
		kill -STOP "$PAUSED_BRIDGE"
	fi
	touch "$WORKSPACE/$mode.release"
	wait_for "queued $mode image" "$REPLY_TIMEOUT" grep -qF "stub_llm: queued image $mode" "$WORKSPACE/stub-llm.log"
	staged=("$WORKSPACE/image-handoff/"*)
	[[ ${#staged[@]} -eq 1 && -f ${staged[0]} ]] || fail "expected one private staged image"
	case "$mode" in
	missing) rm -- "${staged[0]}"; reason='local PNG unavailable or mismatched: No such file' ;;
	mismatch)
		IFS= read -r header <"${staged[0]}"
		{
			printf '%s\n' "$header"
			cat "$WORKSPACE/replacement.png"
		} >"${staged[0]}"
		reason='image handoff content changed'
		;;
	stale) reason='Matrix image origin is not part of the current live thread binding' ;;
	esac
	if [[ -n $PAUSED_BRIDGE ]]; then
		kill -CONT "$PAUSED_BRIDGE"
		PAUSED_BRIDGE=""
	fi
	wait_for "$mode refusal" "$REPLY_TIMEOUT" grep -qF "$reason" "$BRIDGE_LOG"
	wait_for "$mode image turn completed" "$REPLY_TIMEOUT" completed_request "matrix png fixture $mode" ''
	# A command can bypass the outbox; a later ordinary same-binding reply
	# crosses the delivery queue after both the refusal and the local final.
	probe --dir "$SIGNED_DIR" send --room "$IMAGE_ROOM" --thread-root "$IMAGE_ROOT" \
		--body "image barrier $mode" >/dev/null
	probe --dir "$SIGNED_DIR" expect --room "$IMAGE_ROOM" --sender "$AGENT_MXID" \
		--thread-root "$IMAGE_ROOT" --contains "$MARKER-image-barrier-$mode" --timeout "$REPLY_TIMEOUT" >/dev/null
	image_wire_count=$((image_wire_count + 1))
	[[ $(probe --dir "$SIGNED_DIR" wire --room "$IMAGE_ROOM" --sender "$AGENT_MXID") -eq $image_wire_count ]] ||
		fail "a refused image or local final was sent during $mode (including timeline or another thread)"
done
printf '\033[1;32mPASS\033[0m — native m.image decrypted at the exact originating root; missing, mismatched and stale image sends refused without fallback\n' >&2

fi

if [[ $THREADS -eq 1 ]]; then
# ------------------------------------------------- threaded-sessions cases ---
# The dedicated-room mode: one durable session per Matrix thread, in the group
# room the cases above already gave a room-wide session. That is deliberate —
# enabling the mode has to detach that binding without deleting the session.
#
# Every assertion here is on the *thread relation* of the agent's events, not
# merely on their text: a build that answered in the right room but on the main
# timeline would pass a text-only check while losing the whole feature. The
# main-timeline count is held fixed across the phase for the same reason, so a
# reply that escapes its thread fails a case rather than going unnoticed.

# Send a top-level group-room message and return its event id, which is the
# root of the thread it opens.
group_send_id() {
	local token="$1" body="$2"
	TXN="e2e-$(date +%s%N)"
	mx PUT "/_matrix/client/v3/rooms/$GROUP_URI/send/m.room.message/$TXN" \
		"$token" "$body" | jq -r '.event_id // empty'
}

# Send a message inside the thread rooted at $2, the way a Matrix client does.
thread_send() {
	local token="$1" root="$2" body="$3"
	TXN="e2e-$(date +%s%N)"
	mx PUT "/_matrix/client/v3/rooms/$GROUP_URI/send/m.room.message/$TXN" \
		"$token" "$(jq -nc --arg b "$body" --arg r "$root" \
			'{msgtype:"m.text",body:$b,"m.relates_to":{rel_type:"m.thread",event_id:$r,is_falling_back:true}}')" |
		jq -er '.event_id'
}

# Count agent messages that are threaded onto root $1 and contain $2.
thread_agent_said() {
	mx GET "/_matrix/client/v3/rooms/$GROUP_URI/messages?dir=b&limit=400" \
		"$PUPPET_TOKEN" |
		jq --arg a "$AGENT_MXID" --arg r "$1" --arg s "$2" \
			'[.chunk[]
			  | select(.type == "m.room.message")
			  | select(.sender == $a)
			  | select(.content["m.relates_to"].rel_type == "m.thread")
			  | select(.content["m.relates_to"].event_id == $r)
			  | select(.content.body // "" | contains($s))] | length'
}

thread_said_at_least() {
	local got
	got="$(thread_agent_said "$1" "$2")"
	[[ $got =~ ^[0-9]+$ ]] && [[ $got -ge $3 ]]
}

thread_said_count_is() {
	local got
	got="$(thread_agent_said "$1" "$2")"
	[[ $got =~ ^[0-9]+$ ]] || fail "could not count the agent's messages in thread $1"
	[[ $got -eq $3 ]] || fail "$4 (expected $3 in thread $1, found $got)"
}

# Agent replies carrying the stub's marker that are NOT in any thread. Held
# fixed across this phase: a thread reply that lands here has leaked.
timeline_marker_count() {
	mx GET "/_matrix/client/v3/rooms/$GROUP_URI/messages?dir=b&limit=400" \
		"$PUPPET_TOKEN" |
		jq --arg a "$AGENT_MXID" --arg m "${1:-$MARKER}" \
			'[.chunk[]
			  | select(.type == "m.room.message")
			  | select(.sender == $a)
			  | select(.content["m.relates_to"] == null)
			  | select(.content.body // "" | contains($m))] | length'
}

timeline_markers_are() {
	local got
	got="$(timeline_marker_count)"
	[[ $got =~ ^[0-9]+$ ]] || fail "could not count main-timeline replies"
	[[ $got -eq $1 ]] || fail "$2 (expected $1 main-timeline replies, found $got)"
}

# The session id the newest in-thread `!chaz info` reported for thread $1.
# `dir=b` returns newest first, so `.[0]` is the latest answer.
session_id_in_thread() {
	mx GET "/_matrix/client/v3/rooms/$GROUP_URI/messages?dir=b&limit=400" \
		"$PUPPET_TOKEN" |
		jq -r --arg a "$AGENT_MXID" --arg r "$1" \
			'[.chunk[]
			  | select(.type == "m.room.message")
			  | select(.sender == $a)
			  | select(.content["m.relates_to"].event_id == $r)
			  | select(.content.body // "" | startswith("Session: "))]
			 | .[0].content.body // ""' |
		sed -n '1s/^Session: \([^[:space:]]*\).*/\1/p'
}

TIMELINE_MARKERS="$(timeline_marker_count)"
[[ $TIMELINE_MARKERS =~ ^[0-9]+$ ]] || fail "could not baseline main-timeline replies"
log "threaded-sessions: main-timeline reply baseline is $TIMELINE_MARKERS"

# Leave an approval pending on the old room-wide session. Detaching must stop
# its existing callbacks too, not just remove the persisted binding.
log "threaded-sessions: leaving an approval pending on the room-wide session"
group_send "$PUPPET_TOKEN" "$(jq -nc --arg a "$AGENT_MXID" \
	'{msgtype:"m.text",body:"approval thread detached room session","m.mentions":{user_ids:[$a]}}')"
wait_for "room-wide approval prompt" "$REPLY_TIMEOUT" group_said_at_least "Tool approval required" 1

log "threaded-sessions: enabling the dedicated-room mode"
group_send "$PUPPET_TOKEN" \
	"$(jq -nc '{msgtype:"m.text",body:"!chaz room mode threaded-sessions"}')"
wait_for "the room-mode confirmation" "$REPLY_TIMEOUT" \
	group_said_at_least 'Room mode set to `threaded-sessions`' 1
# The room already had a room-wide session, and enabling the mode must detach
# that binding rather than delete the session.
group_said_count_is "Detached the room-wide session" 1 \
	"enabling threaded-sessions did not report detaching the existing room binding"

log "threaded-sessions: the mode is reported on query"
group_send "$STRANGER_TOKEN" "$(jq -nc '{msgtype:"m.text",body:"!chaz room mode normal"}')"
group_send "$PUPPET_TOKEN" "$(jq -nc '{msgtype:"m.text",body:"!chaz room mode"}')"
wait_for "the room-mode report" "$REPLY_TIMEOUT" \
	group_said_at_least "This room's mode is \`threaded-sessions\`" 1
mx PUT "/_matrix/client/v3/rooms/$(jq -rn --arg r "$ROOM_ID" '$r|@uri')/send/m.room.message/e2e-$(date +%s%N)" \
    "$PUPPET_TOKEN" '{"msgtype":"m.text","body":"!chaz room mode"}' >/dev/null
wait_for "the other room remains normal" "$REPLY_TIMEOUT" \
    replies_at_least 1 "This room's mode is \`normal\`"

# Case T1 — two top-level messages, two threads, two sessions. Neither message
# mentions the bot: a dedicated room needs no mention, and asserting that here
# is what distinguishes the mode from the @-mention path above.
log "Case T1: two top-level messages open two independent threads"
FORBIDDEN_ROOT="$(group_send_id "$STRANGER_TOKEN" '{"msgtype":"m.text","body":"unauthorized thread opener"}')"
NOTICE_ROOT="$(group_send_id "$PUPPET_TOKEN" '{"msgtype":"m.notice","body":"non-text thread opener"}')"
ROOT_A="$(group_send_id "$PUPPET_TOKEN" "$(jq -nc '{msgtype:"m.text",body:"thread alpha opener"}')")"
[[ -n $ROOT_A ]] || fail "could not send the first top-level message"
wait_for "the reply inside thread alpha" "$REPLY_TIMEOUT" \
	thread_said_at_least "$ROOT_A" "$MARKER" 1

ROOT_B="$(group_send_id "$PUPPET_TOKEN" "$(jq -nc '{msgtype:"m.text",body:"thread beta opener"}')")"
[[ -n $ROOT_B ]] || fail "could not send the second top-level message"
[[ $ROOT_A != "$ROOT_B" ]] || fail "the homeserver returned the same event id twice"
wait_for "the reply inside thread beta" "$REPLY_TIMEOUT" \
	thread_said_at_least "$ROOT_B" "$MARKER" 1

thread_said_count_is "$FORBIDDEN_ROOT" "" 0 "unauthorized text opened a thread"
thread_said_count_is "$NOTICE_ROOT" "" 0 "non-text event opened a thread"
! grep '^stub_llm: request:' "$WORKSPACE/stub-llm.log" | grep -qE 'unauthorized thread opener|non-text thread opener' ||
	fail "an ineligible event entered the model context"

# Case T2 — a thread-local session command answers in its own thread, about its
# own session. This is both the command-routing case and how the two sessions
# are proved distinct: the ids come from the sessions themselves.
log "Case T2: thread-local !chaz info answers in-thread about that thread's session"
thread_send "$PUPPET_TOKEN" "$ROOT_A" "!chaz info" >/dev/null
wait_for "thread alpha's info reply" "$REPLY_TIMEOUT" \
	thread_said_at_least "$ROOT_A" "Session: " 1
thread_send "$PUPPET_TOKEN" "$ROOT_B" "!chaz info" >/dev/null
wait_for "thread beta's info reply" "$REPLY_TIMEOUT" \
	thread_said_at_least "$ROOT_B" "Session: " 1

SESSION_A="$(session_id_in_thread "$ROOT_A")"
SESSION_B="$(session_id_in_thread "$ROOT_B")"
[[ -n $SESSION_A ]] || fail "thread alpha's info reply named no session"
[[ -n $SESSION_B ]] || fail "thread beta's info reply named no session"
[[ $SESSION_A != "$SESSION_B" ]] ||
	fail "both threads resolved to the same session ($SESSION_A) — context is shared"
log "threaded-sessions: alpha=$SESSION_A beta=$SESSION_B"

# Each session's binding is keyed by its own root event, so the channel `info`
# reports carries that root. A room-keyed binding would not. Dumped first so a
# failure here is diagnosable from a --keep workspace rather than only from the
# assertion's name.
mx GET "/_matrix/client/v3/rooms/$GROUP_URI/messages?dir=b&limit=400" \
	"$PUPPET_TOKEN" >"$WORKSPACE/group-messages.json"
thread_info_names_root() { thread_said_at_least "$1" "$1" 1; }
wait_for "thread alpha's info to name its own root event" 30 \
	thread_info_names_root "$ROOT_A"
wait_for "thread beta's info to name its own root event" 30 \
	thread_info_names_root "$ROOT_B"

log "Case T2b: a mutating command is local to alpha"
ROOM_NAME_PATH="/_matrix/client/v3/rooms/$GROUP_URI/state/m.room.name"
mx PUT "$ROOM_NAME_PATH/" "$PUPPET_TOKEN" '{"name":"Threaded group room"}' >/dev/null
ROOM_NAME_BEFORE="$(mx GET "$ROOM_NAME_PATH" "$PUPPET_TOKEN" | jq -er .name)"
[[ $ROOM_NAME_BEFORE == "Threaded group room" ]] || fail "room-name positive control missing"
thread_send "$PUPPET_TOKEN" "$ROOT_A" "!chaz name alpha-work" >/dev/null
wait_for "thread alpha's rename" "$REPLY_TIMEOUT" thread_said_at_least "$ROOT_A" "Session name updated." 1
[[ $(mx GET "$ROOM_NAME_PATH" "$PUPPET_TOKEN" | jq -er .name) == "$ROOM_NAME_BEFORE" ]] || fail "thread alias renamed the room"
thread_said_count_is "$ROOT_A" "alpha-work" 0 "thread alias echoed in alpha"
thread_said_count_is "$ROOT_B" "alpha-work" 0 "thread alias leaked to beta"
[[ $(timeline_marker_count "alpha-work") == 0 ]] || fail "thread alias leaked onto the timeline"
thread_send "$PUPPET_TOKEN" "$ROOT_A" "!chaz send unrelated room history" >/dev/null
wait_for "whole-room send refusal" "$REPLY_TIMEOUT" thread_said_at_least "$ROOT_A" "unavailable in thread contexts" 1
thread_send "$PUPPET_TOKEN" "$ROOT_A" '!chaz clear' >/dev/null
wait_for "thread clear refusal" "$REPLY_TIMEOUT" thread_said_at_least "$ROOT_A" 'resets a room-wide session' 1
# The proxy positively proves both roots were redelivered; each still ran once.
for root in "$ROOT_A" "$ROOT_B"; do
	grep -qF "redelivered: $root" "$WORKSPACE/duplicate-sync.log" || fail "proxy did not redeliver root $root"
	thread_said_count_is "$root" "$MARKER" 1 "duplicate root delivery ran a second turn"
done

# Case T3 — a reply inside a thread continues that session instead of forking a
# third one, and the other thread is untouched.
log "Case T3: a thread reply continues its own session"
BETA_REPLIES_BEFORE="$(thread_agent_said "$ROOT_B" "$MARKER")"
ALPHA_REPLY="$(thread_send "$PUPPET_TOKEN" "$ROOT_A" "still talking in alpha")"
wait_for "the second reply inside thread alpha" "$REPLY_TIMEOUT" \
	thread_said_at_least "$ROOT_A" "$MARKER" 2
thread_send "$PUPPET_TOKEN" "$ROOT_A" "!chaz info" >/dev/null
wait_for "thread alpha's second info reply" "$REPLY_TIMEOUT" \
	thread_said_at_least "$ROOT_A" "Session: " 2
[[ "$(session_id_in_thread "$ROOT_A")" == "$SESSION_A" ]] ||
	fail "a reply in thread alpha forked a new session"
thread_said_count_is "$ROOT_A" "alpha-work" 0 "thread alias appeared in info"
thread_send "$PUPPET_TOKEN" "$ROOT_A" "!chaz sessions" >/dev/null
wait_for "thread-local session listing" "$REPLY_TIMEOUT" thread_said_at_least "$ROOT_A" "Sessions:" 1
thread_said_count_is "$ROOT_A" "alpha-work" 0 "thread alias appeared in session listing"
thread_said_count_is "$ROOT_B" "$MARKER" "$BETA_REPLIES_BEFORE" \
	"a reply in thread alpha produced a reply in thread beta"
timeline_markers_are "$TIMELINE_MARKERS" "a thread's reply leaked onto the main timeline"

grep -qxF "redelivered: $ALPHA_REPLY" "$WORKSPACE/duplicate-sync.log" || fail "proxy did not redeliver alpha's reply"
ALPHA_TURNS="$(grep '^stub_llm: turn:' "$WORKSPACE/stub-llm.log" | grep -c 'thread alpha opener' || true)"
[[ $ALPHA_TURNS -eq 2 ]] || fail "redelivered root/reply produced $ALPHA_TURNS alpha turns, expected 2"
! grep '^stub_llm: request:' "$WORKSPACE/stub-llm.log" | grep 'thread alpha opener' | grep -q 'thread beta opener' || fail "sibling history leaked into alpha"

# Tool prompts in two simultaneous threads. A text decision cannot reach its
# sibling, and a reaction resolves by its prompt event ID, not the room.
log "Case T4a: simultaneous approvals are isolated by thread"
APPROVAL_A="$(group_send_id "$PUPPET_TOKEN" "$(jq -nc '{msgtype:"m.text",body:"approval thread alpha"}')")"
APPROVAL_B="$(group_send_id "$PUPPET_TOKEN" "$(jq -nc '{msgtype:"m.text",body:"approval thread beta"}')")"
wait_for "alpha approval prompt" "$REPLY_TIMEOUT" thread_said_at_least "$APPROVAL_A" "Tool approval required" 1
wait_for "beta approval prompt" "$REPLY_TIMEOUT" thread_said_at_least "$APPROVAL_B" "Tool approval required" 1
# A top-level decision is not allowed to resolve either child.
group_send "$PUPPET_TOKEN" "$(jq -nc '{msgtype:"m.text",body:"!chaz approve"}')"
wait_for "top-level approval refusal" "$REPLY_TIMEOUT" group_said_at_least "No pending approval requests" 1
thread_said_count_is "$APPROVAL_A" "$MARKER" 0 "top-level approve resolved alpha"
thread_said_count_is "$APPROVAL_B" "$MARKER" 0 "top-level approve resolved beta"

# A real ordinary final has an exact native event ID. The loopback model logs
# its actual request, including assistant envelopes, not just user text.
log "Case T4f: ordinary reply reactions annotate only the next addressed turn"
feedback_turn() {
	thread_send "$PUPPET_TOKEN" "$1" "feedback-probe-$2" >/dev/null
	wait_for "feedback-probe-$2 reply" "$REPLY_TIMEOUT" \
		thread_said_at_least "$1" "$MARKER feedback-probe-$2" 1
}
FEEDBACK_ROOT="$(group_send_id "$PUPPET_TOKEN" '{"msgtype":"m.text","body":"feedback-probe-target"}')"
wait_for "feedback target reply" "$REPLY_TIMEOUT" \
	thread_said_at_least "$FEEDBACK_ROOT" "$MARKER feedback-probe-target" 1
FEEDBACK_REPLY="$(mx GET "/_matrix/client/v3/rooms/$GROUP_URI/messages?dir=b&limit=400" "$PUPPET_TOKEN" |
	jq -er --arg a "$AGENT_MXID" --arg r "$FEEDBACK_ROOT" --arg b "$MARKER feedback-probe-target" \
		'first(.chunk[] | select(.sender==$a and .content["m.relates_to"].event_id==$r and .content.body==$b)).event_id')"
# Confirm the bridge processed the exact event (including redelivery) before
# checking idle or moving the acceptance cut. HTTP PUT alone cannot prove it.
sync_observed() {
	local token
	token="$(awk -v event="$1" '$1=="batch:" && $2==event {print $3; exit}' "$WORKSPACE/duplicate-sync.log")"
	[[ -n $token ]] && grep -qxF "since: $token" "$WORKSPACE/duplicate-sync.log"
}
reaction() {
	mx PUT "/_matrix/client/v3/rooms/$GROUP_URI/send/m.reaction/e2e-$(date +%s%N)" "$1" \
		"$(jq -nc --arg e "$2" --arg key "$3" '{"m.relates_to":{rel_type:"m.annotation",event_id:$e,key:$key}}')" | jq -er .event_id
}
redact_reaction() {
	local event
	event="$(mx PUT "/_matrix/client/v3/rooms/$GROUP_URI/redact/$(jq -rn --arg e "$1" '$e|@uri')/e2e-$(date +%s%N)" \
		"$PUPPET_TOKEN" '{}' | jq -er .event_id)"
	wait_for "bridge processed redaction" "$REPLY_TIMEOUT" sync_observed "$event"
}
TURNS_BEFORE="$(stub_requests)"
OK_REACTION="$(reaction "$PUPPET_TOKEN" "$FEEDBACK_REPLY" '✅')"
REMOVED_REACTION="$(reaction "$PUPPET_TOKEN" "$FEEDBACK_REPLY" '👎')"
FORBIDDEN_REACTION="$(reaction "$STRANGER_TOKEN" "$FEEDBACK_REPLY" '🎉')"
WRONG_REACTION="$(reaction "$PUPPET_TOKEN" "$FEEDBACK_ROOT" '❌')"
for event in "$OK_REACTION" "$FORBIDDEN_REACTION" "$WRONG_REACTION"; do
	wait_for "bridge processed reaction $event" "$REPLY_TIMEOUT" sync_observed "$event"
done
redact_reaction "$REMOVED_REACTION"
[[ "$(stub_requests)" == "$TURNS_BEFORE" ]] || fail "a reaction woke the model"
thread_said_count_is "$APPROVAL_A" "$MARKER" 0 "ordinary ✅ resolved alpha approval"
thread_said_count_is "$APPROVAL_B" "$MARKER" 0 "ordinary ✅ resolved beta approval"
thread_send "$PUPPET_TOKEN" "$APPROVAL_A" "!chaz approve" >/dev/null
wait_for "alpha approval acknowledgement" "$REPLY_TIMEOUT" thread_said_at_least "$APPROVAL_A" "✅ Approved" 1
wait_for "alpha approved result" "$REPLY_TIMEOUT" thread_said_at_least "$APPROVAL_A" "$MARKER" 1
thread_said_count_is "$APPROVAL_B" "$MARKER" 0 "alpha approve resolved beta"
PROMPT_B="$(mx GET "/_matrix/client/v3/rooms/$GROUP_URI/messages?dir=b&limit=400" "$PUPPET_TOKEN" |
	jq -r --arg a "$AGENT_MXID" --arg r "$APPROVAL_B" '[.chunk[] | select(.sender==$a and .content["m.relates_to"].event_id==$r) | select(.content.body // "" | contains("Tool approval required"))][0].event_id')"
mx PUT "/_matrix/client/v3/rooms/$GROUP_URI/send/m.reaction/e2e-$(date +%s%N)" "$PUPPET_TOKEN" \
	"$(jq -nc --arg e "$PROMPT_B" '{"m.relates_to":{rel_type:"m.annotation",event_id:$e,key:"❌"}}')" >/dev/null
wait_for "beta reaction denial result" "$REPLY_TIMEOUT" thread_said_at_least "$APPROVAL_B" "$MARKER" 1
# Exercise the complementary text deny and reaction approve paths too.
APPROVAL_C="$(group_send_id "$PUPPET_TOKEN" "$(jq -nc '{msgtype:"m.text",body:"approval thread text-deny"}')")"
wait_for "text-deny prompt" "$REPLY_TIMEOUT" thread_said_at_least "$APPROVAL_C" "Tool approval required" 1
thread_send "$PUPPET_TOKEN" "$APPROVAL_C" "!chaz deny" >/dev/null
wait_for "text-deny acknowledgement" "$REPLY_TIMEOUT" thread_said_at_least "$APPROVAL_C" "❌ Denied" 1
wait_for "text-deny result" "$REPLY_TIMEOUT" thread_said_at_least "$APPROVAL_C" "$MARKER" 1

SIBLING_ROOT="$(group_send_id "$PUPPET_TOKEN" '{"msgtype":"m.text","body":"feedback-probe-sibling"}')"
wait_for "sibling feedback control" "$REPLY_TIMEOUT" \
	thread_said_at_least "$SIBLING_ROOT" "$MARKER feedback-probe-sibling" 1
feedback_turn "$FEEDBACK_ROOT" positive
feedback_turn "$FEEDBACK_ROOT" unchanged
redact_reaction "$OK_REACTION"
feedback_turn "$FEEDBACK_ROOT" removed
NEW_REACTION="$(reaction "$PUPPET_TOKEN" "$FEEDBACK_REPLY" '✅')"
wait_for "bridge processed re-add" "$REPLY_TIMEOUT" sync_observed "$NEW_REACTION"
feedback_turn "$FEEDBACK_ROOT" readded

assert_feedback_requests() {
	python3 - "$WORKSPACE/stub-llm.log" "$MARKER" "$STRANGER_MXID" <<'PY' || fail "incorrect request-level reaction observations"
import json
import sys

path, marker, stranger = sys.argv[1:]
prefix = 'stub_llm: feedback request: '
probes = [json.loads(line.removeprefix(prefix)) for line in open(path) if line.startswith(prefix)]
for phase, expected in [('sibling', []), ('positive', [{'✅': 1}]), ('unchanged', []),
                        ('removed', []), ('readded', [{'✅': 1}]),
                        ('beforeclear', [{'👍': 1}]), ('cleared', [])]:
    target = 'timeline' if phase in ('beforeclear', 'cleared') else 'target'
    requests = [p['messages'] for p in probes if p['marker'] == 'feedback-probe-' + phase]
    assert len(requests) == 1, (phase, len(requests))
    observed = []
    for message in requests[0]:
        try:
            content = json.loads(message.get('content') or '')
        except (ValueError, TypeError):
            continue
        if isinstance(content, dict) and 'reaction_observation' in content:
            assert message['role'] == 'assistant', (phase, message)
            assert content['kind'] == 'matrix_reply' and content['delivery'] == 'sent', (phase, content)
            assert content['body'] == marker + ' feedback-probe-' + target, (phase, content)
            observed.append(content['reaction_observation'])
    assert stranger not in json.dumps(requests[0]), phase
    assert observed == expected, (phase, observed, expected)
PY
}

# Case T4 — the room-wide verbs are refused rather than silently doing the
# room-wide thing, at the top level and inside a thread alike.
log "Case T4: attach/detach and top-level session commands are refused"
group_send "$PUPPET_TOKEN" "$(jq -nc '{msgtype:"m.text",body:"!chaz detach"}')"
wait_for "the top-level detach refusal" "$REPLY_TIMEOUT" \
	group_said_at_least "so \`attach\`/\`detach\`/\`participation\` are refused here" 1
thread_send "$PUPPET_TOKEN" "$ROOT_A" "!chaz detach" >/dev/null
wait_for "the in-thread detach refusal" "$REPLY_TIMEOUT" \
	thread_said_at_least "$ROOT_A" "are refused inside a thread" 1
group_send "$PUPPET_TOKEN" "$(jq -nc '{msgtype:"m.text",body:"!chaz sessions"}')"
wait_for "the top-level session-command refusal" "$REPLY_TIMEOUT" \
	group_said_at_least "no room-wide session for a session command to act on" 1

# A request that expires must be announced inside its own thread.
EXPIRY_ROOT="$(group_send_id "$PUPPET_TOKEN" "$(jq -nc '{msgtype:"m.text",body:"approval thread expiry"}')")"
wait_for "expiry prompt" "$REPLY_TIMEOUT" thread_said_at_least "$EXPIRY_ROOT" "Tool approval required" 1
# The notice cannot appear before the daemon's approval timeout elapses.
wait_for "in-thread expiry notice" "$((APPROVAL_TIMEOUT + REPLY_TIMEOUT))" \
	thread_said_at_least "$EXPIRY_ROOT" "expired with no answer" 1
thread_send "$PUPPET_TOKEN" "$EXPIRY_ROOT" "!chaz approve" >/dev/null
wait_for "no expired pending approval" "$REPLY_TIMEOUT" thread_said_at_least "$EXPIRY_ROOT" "No pending approval requests" 1

# The old room-wide request has also expired by this barrier. Neither its
# final answer nor its expiry notice may reach the detached main timeline.
timeline_markers_are "$TIMELINE_MARKERS" "a detached room-wide session still delivered a reply"
[[ "$(timeline_marker_count 'expired with no answer')" -eq 0 ]] ||
	fail "a detached room-wide session still delivered an approval expiry"

# Case T6 — back to `normal`. New top-level traffic uses the room-wide session
# again, and the threads opened under the old mode are not stranded.
log "Case T6: reverting to normal keeps existing threads working"
group_send "$PUPPET_TOKEN" "$(jq -nc '{msgtype:"m.text",body:"!chaz room mode normal"}')"
wait_for "the revert confirmation" "$REPLY_TIMEOUT" \
	group_said_at_least 'Room mode set to `normal`' 1

group_send "$PUPPET_TOKEN" "$(jq -nc --arg a "$AGENT_MXID" \
	--arg b "top level after reverting to normal" \
	'{msgtype:"m.text",body:$b} + {"m.mentions":{user_ids:[$a]}}')"
timeline_markers_above() {
	local got
	got="$(timeline_marker_count)"
	[[ $got =~ ^[0-9]+$ ]] && [[ $got -gt $1 ]]
}
wait_for "a main-timeline reply after the revert" "$REPLY_TIMEOUT" \
	timeline_markers_above "$TIMELINE_MARKERS"

thread_send "$PUPPET_TOKEN" "$ROOT_A" "alpha after reverting to normal" >/dev/null
wait_for "the third reply inside thread alpha" "$REPLY_TIMEOUT" \
	thread_said_at_least "$ROOT_A" "$MARKER" 3
thread_send "$PUPPET_TOKEN" "$ROOT_A" "!chaz info" >/dev/null
wait_for "thread alpha's info reply after the revert" "$REPLY_TIMEOUT" \
	thread_said_at_least "$ROOT_A" "Session: " 3
[[ "$(session_id_in_thread "$ROOT_A")" == "$SESSION_A" ]] ||
	fail "reverting the room to normal stranded thread alpha onto a different session"

# Clear resets only the room-wide session. Establish observable feedback on
# that route first, then leave a changed count unconsumed when it is replaced.
log "Case T6a: clearing the main timeline drops pending feedback from the old session"
timeline_feedback_turn() {
	group_send "$PUPPET_TOKEN" "$(jq -nc --arg a "$AGENT_MXID" --arg b "feedback-probe-$1" \
		'{msgtype:"m.text",body:$b,"m.mentions":{user_ids:[$a]}}')"
	wait_for "feedback-probe-$1 timeline reply" "$REPLY_TIMEOUT" \
		timeline_marker_count_is "$MARKER feedback-probe-$1" 1
}
timeline_marker_count_is() { [[ "$(timeline_marker_count "$1")" == "$2" ]]; }
timeline_feedback_turn timeline
TIMELINE_REPLY="$(mx GET "/_matrix/client/v3/rooms/$GROUP_URI/messages?dir=b&limit=400" "$PUPPET_TOKEN" |
	jq -er --arg a "$AGENT_MXID" --arg b "$MARKER feedback-probe-timeline" \
		'first(.chunk[] | select(.sender==$a and .content["m.relates_to"]==null and .content.body==$b)).event_id')"
NEW_REACTION="$(reaction "$PUPPET_TOKEN" "$TIMELINE_REPLY" '👍')"
wait_for "bridge observed timeline reaction" "$REPLY_TIMEOUT" sync_observed "$NEW_REACTION"
timeline_feedback_turn beforeclear
NEW_REACTION="$(reaction "$PUPPET_TOKEN" "$TIMELINE_REPLY" '✅')"
wait_for "bridge observed change before clear" "$REPLY_TIMEOUT" sync_observed "$NEW_REACTION"
group_send "$PUPPET_TOKEN" '{"msgtype":"m.text","body":"!chaz clear"}'
wait_for "fresh Chaz session" "$REPLY_TIMEOUT" group_said_at_least 'Started a fresh Chaz session:' 1
timeline_feedback_turn cleared
assert_feedback_requests
printf '\033[1;32mPASS\033[0m — ordinary reply feedback: exact selected final, scope, replay, redaction, cutoff and no reaction wake or approval\n' >&2

# Case T6b — re-enable the mode. The room-wide session the revert created is
# detached in turn, still without deleting anything, and the restart cases below
# run in a dedicated room again.
log "Case T6b: re-enabling threaded-sessions detaches the new room-wide session"
group_send "$PUPPET_TOKEN" \
	"$(jq -nc '{msgtype:"m.text",body:"!chaz room mode threaded-sessions"}')"
wait_for "the second detach confirmation" "$REPLY_TIMEOUT" \
	group_said_at_least "Detached the room-wide session" 2
# The revert's main-timeline reply is legitimate; nothing after this may add one.
TIMELINE_MARKERS="$(timeline_marker_count)"

# Restarts come last: they must keep existing threads and a response that was
# in flight working, and every session they touch was created beforehand.
# Queue a delayed response, stop the bridge before it returns, then make
# startup reattachment deliver it without another inbound thread event.
log "Case T4b: delayed response while the bridge is offline"
DELAYED_ROOT="$(group_send_id "$PUPPET_TOKEN" "$(jq -nc '{msgtype:"m.text",body:"delayed thread response"}')")"
wait_for "delayed model request" "$REPLY_TIMEOUT" grep -q "delaying thread response" "$WORKSPACE/stub-llm.log"
kill -TERM "$BRIDGE_PID"
wait_for "bridge to exit" 30 sh -c "! kill -0 $BRIDGE_PID 2>/dev/null"
curl -sf --max-time "$CURL_MAX_TIME" "http://127.0.0.1:$STUB_PORT/release-delayed" >/dev/null
wait_for "delayed model response" "$REPLY_TIMEOUT" grep -q "released thread response" "$WORKSPACE/stub-llm.log"
restart_bridge bridge-delayed
wait_for "delayed thread delivery after restart" "$REPLY_TIMEOUT" thread_said_at_least "$DELAYED_ROOT" "$MARKER" 1
timeline_markers_are "$TIMELINE_MARKERS" "a delayed reply leaked onto the main timeline"

# Case T5 — restart the bridge. A thread's routing lives in the session's
# durable binding, so the restarted bridge must reattach it from that binding
# and keep answering in-thread. Waiting for the startup-attach line first makes
# this a test of the reattachment path rather than of the inbound path
# re-deriving it.
log "Case T5: restarting the bridge mid-thread"
restart_bridge bridge-threaded
wait_for "bridge to come back online" 120 grep -q "The client is ready" "$BRIDGE_LOG"
wait_for "the bridge to reattach its thread channels at startup" 120 \
	grep -qF "$ROOT_A" "$BRIDGE_LOG"

thread_send "$PUPPET_TOKEN" "$ROOT_A" "alpha after the bridge restart" >/dev/null
wait_for "the fourth reply inside thread alpha" "$REPLY_TIMEOUT" \
	thread_said_at_least "$ROOT_A" "$MARKER" 4
timeline_markers_are "$TIMELINE_MARKERS" \
	"a thread's reply leaked onto the main timeline after restart"

log "Case T5b: restarting the daemon preserves thread beta"
kill -TERM "$DAEMON_PID"
wait_for "daemon to exit" 30 sh -c "! kill -0 $DAEMON_PID 2>/dev/null"
retire_pid "$DAEMON_PID"
spawn daemon-threaded "$CHAZ_BIN" --config "$DAEMON_CONFIG" daemon
DAEMON_PID="$SPAWNED_PID"
wait_for "daemon restart in threaded mode" 120 grep -q "daemon ready" "$WORKSPACE/daemon-threaded.log"
thread_send "$PUPPET_TOKEN" "$ROOT_B" "beta after daemon restart" >/dev/null
# The message is sent at daemon readiness, without waiting for beta's own
# watch. Verify both adoption and a fresh answer, not a replay of an old post.
beta_adopted() {
	grep -F "$SESSION_B" "$WORKSPACE/daemon-threaded.log" | grep -q "registered bridge-exposed session"
}
wait_for "the restarted daemon to adopt thread beta" 300 beta_adopted
wait_for "beta response after daemon restart" "$REPLY_TIMEOUT" thread_said_at_least "$ROOT_B" "$MARKER beta-restart-ok" 1
thread_send "$PUPPET_TOKEN" "$ROOT_B" "!chaz info" >/dev/null
wait_for "beta info after daemon restart" "$REPLY_TIMEOUT" thread_said_at_least "$ROOT_B" "Session: " 2
[[ "$(session_id_in_thread "$ROOT_B")" == "$SESSION_B" ]] || fail "daemon restart changed beta's session"
thread_said_count_is "$ROOT_B" "$MARKER" 2 "restart replayed beta's old reply or duplicated the new one"
thread_said_count_is "$ROOT_A" "beta-restart-ok" 0 "beta's restart reply leaked to alpha"
timeline_markers_are "$TIMELINE_MARKERS" "beta's restart reply leaked onto the main timeline"
# Two bridge restarts have reattached the expiry thread by now; an approval
# that expired before them is history, not a new event to announce.
thread_said_count_is "$EXPIRY_ROOT" "expired with no answer" 1 \
	"a bridge restart re-announced an old approval expiry"

printf '\033[1;32mPASS\033[0m — threaded sessions: per-thread sessions, duplicate sync delivery, isolated commands/approvals, delayed replies, bridge/daemon restarts, and mode-switch compatibility\n' >&2

fi

# ----------------------------------------------------------- room reset ---
# The `chaz-matrix rooms` maintenance command, run against the same throwaway
# homeserver and bridge config. It signs in with a fresh throwaway device —
# never the bridge's own session — so leaving rooms here is harmless to the
# still-running bridge, whose sync merely observes the membership changes. This
# phase runs last: every message case above is already done, and the bridge's
# auto-join only fires on a new invite, so nothing re-joins behind it.

log "room reset: dry-run"
"$CHAZ_MATRIX_BIN" --config "$BRIDGE_CONFIG" rooms leave-all >"$WORKSPACE/rooms-dryrun.log" 2>&1 ||
	fail "rooms dry-run failed (see $WORKSPACE/rooms-dryrun.log)"
grep -q "dry-run" "$WORKSPACE/rooms-dryrun.log" ||
	fail "rooms dry-run did not report dry-run mode (see $WORKSPACE/rooms-dryrun.log)"
grep -qF "$ROOM_ID" "$WORKSPACE/rooms-dryrun.log" ||
	fail "rooms dry-run did not list the DM room (see $WORKSPACE/rooms-dryrun.log)"
grep -qF "$GROUP_ROOM_ID" "$WORKSPACE/rooms-dryrun.log" ||
	fail "rooms dry-run did not list the group room (see $WORKSPACE/rooms-dryrun.log)"
! grep -qE "^left " "$WORKSPACE/rooms-dryrun.log" ||
	fail "rooms dry-run left a room (see $WORKSPACE/rooms-dryrun.log)"

log "room reset: execute"
"$CHAZ_MATRIX_BIN" --config "$BRIDGE_CONFIG" rooms leave-all --execute >"$WORKSPACE/rooms-execute.log" 2>&1 ||
	fail "rooms --execute failed (see $WORKSPACE/rooms-execute.log)"
grep -qF "left $ROOM_ID" "$WORKSPACE/rooms-execute.log" ||
	fail "rooms --execute did not leave the DM room (see $WORKSPACE/rooms-execute.log)"
grep -qF "left $GROUP_ROOM_ID" "$WORKSPACE/rooms-execute.log" ||
	fail "rooms --execute did not leave the group room (see $WORKSPACE/rooms-execute.log)"
grep -q "failed 0" "$WORKSPACE/rooms-execute.log" ||
	fail "rooms --execute summary did not report 0 failed (see $WORKSPACE/rooms-execute.log)"

log "room reset: dry-run after execute (idempotence)"
"$CHAZ_MATRIX_BIN" --config "$BRIDGE_CONFIG" rooms list >"$WORKSPACE/rooms-dryrun2.log" 2>&1 ||
	fail "rooms dry-run (after execute) failed (see $WORKSPACE/rooms-dryrun2.log)"
grep -q "nothing to do" "$WORKSPACE/rooms-dryrun2.log" ||
	fail "rooms dry-run after execute did not report nothing to do (see $WORKSPACE/rooms-dryrun2.log)"
! grep -qF "$ROOM_ID" "$WORKSPACE/rooms-dryrun2.log" ||
	fail "rooms dry-run after execute still listed the DM room (see $WORKSPACE/rooms-dryrun2.log)"
! grep -qF "$GROUP_ROOM_ID" "$WORKSPACE/rooms-dryrun2.log" ||
	fail "rooms dry-run after execute still listed the group room (see $WORKSPACE/rooms-dryrun2.log)"

# The agent's password must never appear in any of the three outputs, even
# though the bridge config that resolves it carries the literal value.
for out in rooms-dryrun rooms-execute rooms-dryrun2; do
	grep -qF "$AGENT_PASSWORD" "$WORKSPACE/$out.log" &&
		fail "agent password leaked into rooms output ($WORKSPACE/$out.log)"
done

printf '\033[1;32mPASS\033[0m — room reset passed (dry-run lists, --execute leaves, re-run idempotent, no secret leaked)\n' >&2

# The rejoin and context cases count the ordinary phase's DM replies, so the
# threaded-only fixture skips them.
if [[ $THREADS -eq 0 ]]; then
# Rejoining the same room must not import messages sent during the absence
# or reimport old live prompts and bot replies.
log "rejoin: inviting the bridge back into the DM"
sleep 3 # Let the running bridge observe the leave before posting absent-period history.
ROOM_URI="$(jq -rn --arg r "$ROOM_ID" '$r|@uri')"
REJOIN_CLEARED="older history during the absence"
TXN="e2e-$(date +%s%N)"
mx PUT "/_matrix/client/v3/rooms/$ROOM_URI/send/m.room.message/$TXN" \
    "$PUPPET_TOKEN" "$(jq -nc --arg b "$REJOIN_CLEARED" '{msgtype:"m.text",body:$b}')" >/dev/null
TXN="e2e-$(date +%s%N)"
mx PUT "/_matrix/client/v3/rooms/$ROOM_URI/send/m.room.message/$TXN" \
    "$PUPPET_TOKEN" '{"msgtype":"m.text","body":"!chaz clear"}' >/dev/null
REJOIN_HISTORY="history while the bridge was absent"
TXN="e2e-$(date +%s%N)"
mx PUT "/_matrix/client/v3/rooms/$ROOM_URI/send/m.room.message/$TXN" \
    "$PUPPET_TOKEN" "$(jq -nc --arg b "$REJOIN_HISTORY" '{msgtype:"m.text",body:$b}')" >/dev/null
TURNS_BEFORE_REJOIN="$(stub_requests)"
CUTOFFS_BEFORE_REJOIN="$(join_cutoff_count "$ROOM_ID")"
mx POST "/_matrix/client/v3/rooms/$ROOM_URI/invite" "$PUPPET_TOKEN" \
    "$(jq -nc --arg a "$AGENT_MXID" '{user_id:$a}')" >/dev/null
wait_for "bridge to rejoin the DM" 90 agent_joined
wait_for "new DM join cutoff after rejoin" 90 join_cutoff_advanced "$ROOM_ID" "$CUTOFFS_BEFORE_REJOIN"
REJOIN_PROMPT="addressed after rejoin"
TXN="e2e-$(date +%s%N)"
mx PUT "/_matrix/client/v3/rooms/$ROOM_URI/send/m.room.message/$TXN" \
    "$PUPPET_TOKEN" "$(jq -nc --arg b "$REJOIN_PROMPT" '{msgtype:"m.text",body:$b}')" >/dev/null
wait_for "rejoin prompt to reach the model" "$REPLY_TIMEOUT" \
    grep -qF "$REJOIN_PROMPT" "$WORKSPACE/stub-llm.log"
wait_for "eighth DM reply after rejoin" "$REPLY_TIMEOUT" replies_at_least 8
[[ "$(stub_requests)" -eq $((TURNS_BEFORE_REJOIN + 1)) ]] ||
    fail "rejoin history triggered a model turn"
REJOIN_CONTEXT="$(grep '^stub_llm: turn:' "$WORKSPACE/stub-llm.log" | grep -F "$REJOIN_PROMPT")"
[[ "$REJOIN_CONTEXT" != *"$REJOIN_HISTORY"* ]] || fail "history during the absence reached the model after rejoin"
[[ "$REJOIN_CONTEXT" != *"$REJOIN_CLEARED"* ]] || fail "history before clear was imported on rejoin"
[[ "$REJOIN_CONTEXT" != *"second turn"* ]] || fail "previous live room events were reimported on rejoin"
# Count real Matrix messages, not model finals or bridge progress rows.
DM_OUTBOUND="$(mx GET "/_matrix/client/v3/rooms/$ROOM_URI/messages?dir=b&limit=200" \
    "$PUPPET_TOKEN" | jq --arg a "$AGENT_MXID" --arg m "$MARKER" \
    '[.chunk[] | select(.type == "m.room.message" and .sender == $a) | select(.content.body // "" | contains($m))] | length')"
[[ "$DM_OUTBOUND" == 8 ]] || fail "expected seven explicit sends and one twelve-round final across the DM lifecycle; found $DM_OUTBOUND"

# The first completion was preserved on the bridge before copied-state
# recovery. Require all eight attempts in the daemon's room-scoped projection.
eight_completed_attempts() { [[ "$(completed_attempts)" -ge 8 ]]; }
wait_for "eight durable completed DM attempts" 60 eight_completed_attempts
COMPLETED="$(completed_attempts)"
printf '\033[1;32mPASS\033[0m — rejoin and durable delivery: %s DM sends, %s completed attempts\n' \
    "$DM_OUTBOUND" "$COMPLETED" >&2

# /context is a bridge-local command, not an agent request. Its persisted
# report must cross the peer boundary and reach exactly the next model turn.
log "context snapshot: bridge report, no wake, next-turn delivery"
CONTEXT_TURNS_BEFORE="$(stub_requests)"
TXN="e2e-$(date +%s%N)"
mx PUT "/_matrix/client/v3/rooms/$ROOM_URI/send/m.room.message/$TXN" \
    "$PUPPET_TOKEN" '{"msgtype":"m.text","body":"!chaz context"}' >/dev/null
context_report_arrived() {
    mx GET "/_matrix/client/v3/rooms/$ROOM_URI/messages?dir=b&limit=200" "$PUPPET_TOKEN" |
        jq -er --arg a "$AGENT_MXID" \
        '[.chunk[] | select(.sender == $a) | .content.body // "" |
          select(contains("Context for agent") and contains("will see this snapshot on its next turn"))][0]' \
        >"$WORKSPACE/context-shown.txt"
}
wait_for "user-visible context report in Matrix" "$REPLY_TIMEOUT" context_report_arrived
[[ "$(stub_requests)" -eq "$CONTEXT_TURNS_BEFORE" ]] || fail "/context woke a model"
context_probe_arrived() {
    mx GET "/_matrix/client/v3/rooms/$ROOM_URI/messages?dir=b&limit=200" "$PUPPET_TOKEN" |
        jq -e --arg a "$AGENT_MXID" --arg marker "$1" \
        '[.chunk[] | select(.sender == $a) | select(.content.body // "" | contains($marker))] | length > 0'
}
for probe in context-probe-once context-probe-after; do
    TXN="e2e-$(date +%s%N)"
    mx PUT "/_matrix/client/v3/rooms/$ROOM_URI/send/m.room.message/$TXN" \
        "$PUPPET_TOKEN" "$(jq -nc --arg b "$probe" '{msgtype:"m.text",body:$b}')" >/dev/null
    wait_for "$probe reply" "$REPLY_TIMEOUT" context_probe_arrived "$probe"
done
[[ "$(stub_requests)" -eq $((CONTEXT_TURNS_BEFORE + 2)) ]] || fail "context command created an extra model turn"
uv run --no-project --offline python - "$WORKSPACE" <<'PY'
import json
from pathlib import Path
import sys
root = Path(sys.argv[1])
report = (root / "context-shown.txt").read_text().split("\n\n(")[0]
probes = [json.loads(line.removeprefix("stub_llm: context probe: "))
          for line in (root / "stub-llm.log").read_text().splitlines()
          if line.startswith("stub_llm: context probe: ")]
assert [p["marker"] for p in probes] == ["context-probe-once", "context-probe-after"], probes
assert len(probes[0]["tails"]) == 1, probes
delivered = probes[0]["tails"][0].split("\n", 1)[1]
# Other enabled extensions can share the same user-role tail message.
assert delivered == report or delivered.startswith(report + "\n\n"), probes
assert probes[1]["tails"] == [], probes
print("PASS — Matrix /context: exact shown snapshot delivered once; no command-triggered model call")
PY

# Explicit detach/attach is administrative: no implicit session creation,
# historical output replay or model turn, and an exact retry is idempotent.
log "attachment lifecycle: detach and reattach the original session"
ATTACH_TURNS_BEFORE="$(stub_requests)"
attachment_outbound_count() {
    mx GET "/_matrix/client/v3/rooms/$ROOM_URI/messages?dir=b&limit=200" "$PUPPET_TOKEN" |
        jq --arg a "$AGENT_MXID" --arg m "$MARKER" \
        '[.chunk[] | select(.sender == $a and (.content.body // "" | contains($m)))] | length'
}
ATTACH_OUTBOUND_BEFORE="$(attachment_outbound_count)"
attachment_notice() {
    mx GET "/_matrix/client/v3/rooms/$ROOM_URI/messages?dir=b&limit=200" "$PUPPET_TOKEN" |
        jq -e --arg a "$AGENT_MXID" --arg text "$1" --argjson n "${2:-1}" \
        '[.chunk[] | select(.sender == $a and .content.body == $text)] | length >= $n'
}
attachment_command() {
    local txn="e2e-$(date +%s%N)"
    mx PUT "/_matrix/client/v3/rooms/$ROOM_URI/send/m.room.message/$txn" \
        "$PUPPET_TOKEN" "$(jq -nc --arg b "$1" '{msgtype:"m.text",body:$b}')" >/dev/null
}
attachment_command '!chaz detach wrong-id'
wait_for "exact-ID detach error" "$REPLY_TIMEOUT" attachment_notice \
    '!chaz Error: session wrong-id is not bound to this room on this login'
attachment_command '!chaz detach'
wait_for "explicit detach acknowledgement" "$REPLY_TIMEOUT" attachment_notice \
    'Room detached. Future messages will create a fresh session.'
for n in 1 2; do
    attachment_command "!chaz attach $DM_SESSION_ID"
    wait_for "idempotent original-session attach $n" "$REPLY_TIMEOUT" attachment_notice \
        "Attached this room to session $DM_SESSION_ID." "$n"
done
[[ "$(stub_requests)" -eq "$ATTACH_TURNS_BEFORE" ]] || fail "attach/detach woke a model"
POST_ATTACH_OUTBOUND="$(attachment_outbound_count)"
[[ "$POST_ATTACH_OUTBOUND" == "$ATTACH_OUTBOUND_BEFORE" ]] || fail "reattach replayed historical output"
attachment_command 'addressed after explicit reattach'
wait_for "new reply after reattach" "$REPLY_TIMEOUT" replies_at_least "$((ATTACH_OUTBOUND_BEFORE + 1))"
printf '\033[1;32mPASS\033[0m — explicit detach/attach: exact-ID errors, original session reused, repeated attach safe, no replay/model wake, new addressed reply delivered\n' >&2

# -------------------------------------------------------- invite + forget ---
# Stop the auto-joiner before creating the invite. Reuse this homeserver and
# the bridge's token for independent membership/history checks.
log "true reset: stopping the bridge and creating a pending invite"
kill -TERM "$BRIDGE_PID"
wait_for "bridge to exit before reset" 30 sh -c "! kill -0 $BRIDGE_PID 2>/dev/null"
retire_pid "$BRIDGE_PID"
AGENT_TOKEN="$(jq -r '.user_session.access_token' "$LOGIN_STATE_DIR/session")"
INVITED_ROOM="$(mx POST /_matrix/client/v3/createRoom "$PUPPET_TOKEN" "$(jq -nc \
    --arg agent "$AGENT_MXID" '{preset:"trusted_private_chat",invite:[$agent]}')" |
    jq -r '.room_id // empty')"
[[ -n $INVITED_ROOM ]] || fail "could not create the reset invite"
GROUP_URI="$(jq -rn --arg r "$GROUP_ROOM_ID" '$r|@uri')"
mx GET "/_matrix/client/v3/rooms/$ROOM_URI/state" "$AGENT_TOKEN" | jq -e 'type == "array"' >/dev/null ||
    fail "joined DM history was not readable before reset"
mx GET "/_matrix/client/v3/rooms/$GROUP_URI/state" "$AGENT_TOKEN" | jq -e 'type == "array"' >/dev/null ||
    fail "plain leave-all unexpectedly removed group history access"

log "true reset: preview leaves membership unchanged"
"$CHAZ_MATRIX_BIN" --config "$BRIDGE_CONFIG" rooms leave-all --reset >"$WORKSPACE/true-reset-preview.log" 2>&1 ||
    fail "true-reset preview failed"
grep -qF "pending invite $INVITED_ROOM" "$WORKSPACE/true-reset-preview.log" ||
    fail "true-reset preview omitted the invite"
grep -qF "joined $ROOM_ID" "$WORKSPACE/true-reset-preview.log" ||
    fail "true-reset preview omitted the joined DM"
mx GET /_matrix/client/v3/joined_rooms "$AGENT_TOKEN" |
    jq -e --arg room "$ROOM_ID" '.joined_rooms == [$room]' >/dev/null ||
    fail "true-reset preview changed joined rooms"
mx GET '/_matrix/client/v3/sync?timeout=0' "$AGENT_TOKEN" |
    jq -e --arg room "$INVITED_ROOM" '(.rooms.invite | keys) == [$room]' >/dev/null ||
    fail "true-reset preview changed pending invites"

log "true reset: reject, leave and forget"
"$CHAZ_MATRIX_BIN" --config "$BRIDGE_CONFIG" rooms leave-all --reset --execute >"$WORKSPACE/true-reset-execute.log" 2>&1 ||
    fail "true-reset execute failed"
grep -qF 'summary: rejected 1, left 1, failed 0, forgot 2, forget-failed 0' "$WORKSPACE/true-reset-execute.log" ||
    fail "true-reset summary did not confirm both rooms were handled"
# Initial /sync responses are cached per device. Use a fresh observer so the
# post-reset check cannot replay the preview's pre-reset invite snapshot.
AGENT_TOKEN="$(mx POST /_matrix/client/v3/login "" "$(jq -nc \
    --arg u "$AGENT_MXID" --arg p "$AGENT_PASSWORD" \
    '{type:"m.login.password",identifier:{type:"m.id.user",user:$u},password:$p}')" |
    jq -er '.access_token // empty')" || fail "could not log in the reset observer"
mx GET /_matrix/client/v3/joined_rooms "$AGENT_TOKEN" | jq -e '.joined_rooms == []' >/dev/null ||
    fail "true reset left joined rooms"
mx GET '/_matrix/client/v3/sync?timeout=0' "$AGENT_TOKEN" |
    jq -e '(.rooms.invite // {} | length) == 0' >/dev/null ||
    fail "true reset left pending invites"
mx GET "/_matrix/client/v3/rooms/$ROOM_URI/state" "$AGENT_TOKEN" |
    jq -e '.errcode == "M_FORBIDDEN"' >/dev/null ||
    fail "true reset did not remove DM history access"
mx GET "/_matrix/client/v3/rooms/$GROUP_URI/state" "$AGENT_TOKEN" | jq -e 'type == "array"' >/dev/null ||
    fail "true reset changed the already-left control room"

"$CHAZ_MATRIX_BIN" --config "$BRIDGE_CONFIG" rooms leave-all --reset --execute >"$WORKSPACE/true-reset-empty.log" 2>&1 ||
    fail "true-reset rerun failed"
grep -qF 'nothing to do (no joined rooms, no pending invites)' "$WORKSPACE/true-reset-empty.log" ||
    fail "true-reset rerun was not empty"
for out in true-reset-preview true-reset-execute true-reset-empty; do
    ! grep -qF "$AGENT_PASSWORD" "$WORKSPACE/$out.log" ||
        fail "agent password leaked into $out"
done
printf '\033[1;32mPASS\033[0m — true reset: nonmutating preview, invite rejected, joined room left, both forgotten, control readable, rerun empty, no secret leaked\n' >&2

# ------------------------------------------------------- workspace cases ---
# The personal workspace on a real homeserver, driven by the cross-signed
# probe device because the Lobby and chats are encrypted. The true reset above
# left the bridge stopped with no rooms; start it again and open a fresh
# encrypted control DM.
#
# Case W1 — setup previews, creates a private Space, Lobby and Notifications
#           chat, then repeat setup resolves to the same room and session
# Case W2 — the Lobby is command-only: plain text reaches no model
# Case W3 — a new chat is private, linked, and answers in its own room only
# Case W4 — after bridge and daemon restarts the chat still answers, and no
#           second room or session appears
log "workspace: restarting the bridge"
spawn bridge-workspace env RUST_LOG="$BRIDGE_RUST_LOG" "$CHAZ_MATRIX_BIN" --config "$BRIDGE_CONFIG"
BRIDGE_PID="$SPAWNED_PID"
BRIDGE_LOG="$WORKSPACE/bridge-workspace.log"
wait_for "bridge to come back for the workspace" 120 grep -q "The client is ready" "$BRIDGE_LOG"
CONTROL_ROOM="$(probe --dir "$SIGNED_DIR" create-dm --invite "$AGENT_MXID")" ||
	fail "could not create the workspace control DM"
probe --dir "$SIGNED_DIR" wait-joined --room "$CONTROL_ROOM" --user "$AGENT_MXID" --timeout 90 ||
	fail "the agent did not join the workspace control DM"

ws_say() { probe --dir "$SIGNED_DIR" send --room "$1" --body "$2" >/dev/null || fail "could not send '$2'"; }
ws_expect() {
	probe --dir "$SIGNED_DIR" expect --room "$1" --sender "$AGENT_MXID" --contains "$2" \
		--timeout "$REPLY_TIMEOUT" >/dev/null || fail "no reply containing '$2' (see $WORKSPACE/probe.log, $BRIDGE_LOG)"
}
# The puppet's pending invitation whose stripped state names the room `$1`.
# Synapse caches a device's initial /sync per request, so each lookup varies
# its filter with a nonce (callers run this in a subshell, so no counter);
# otherwise a check made before the invitation would be replayed.
ws_invited() {
	local filter
	filter="$(jq -rn --arg n "ws-$(date +%s%N)" '{presence:{not_types:[$n]}} | tojson | @uri')"
	mx GET "/_matrix/client/v3/sync?timeout=0&filter=$filter" "$PUPPET_TOKEN" |
		jq -er --arg n "$1" '
		.rooms.invite // {} | to_entries[]
		| select(any(.value.invite_state.events[]; .type == "m.room.name" and .content.name == $n))
		| .key'
}
ws_join() {
	mx POST "/_matrix/client/v3/join/$(jq -rn --arg r "$1" '$r|@uri')" "$PUPPET_TOKEN" '{}' |
		jq -e '.room_id' >/dev/null || fail "puppet could not join $1"
}
ws_state() { mx GET "/_matrix/client/v3/rooms/$(jq -rn --arg r "$1" '$r|@uri')/state" "$PUPPET_TOKEN"; }
# Private by construction, and nobody but the bot and puppet is in or invited.
ws_assert_private() {
	local room="$1" encrypted="$2" state
	state="$(ws_state "$room")"
	jq -e --arg p "$PUPPET_MXID" --arg a "$AGENT_MXID" --argjson enc "$encrypted" '
		(map(select(.type == "m.room.join_rules"))[0].content.join_rule == "invite")
		and (map(select(.type == "m.room.history_visibility"))[0].content.history_visibility == "joined")
		and (map(select(.type == "m.room.guest_access"))[0].content.guest_access == "forbidden")
		and ((map(select(.type == "m.room.encryption")) | length > 0) == $enc)
		and (map(select(.type == "dev.chaz.workspace")) | length == 1)
		and (map(select(.type == "m.room.create"))[0].content["dev.chaz.workspace"]
		     == map(select(.type == "dev.chaz.workspace"))[0].content)
		and (map(select(.type == "m.room.power_levels"))[0].content.users[$p] == 100)
		and ([.[] | select(.type == "m.room.member" and (.content.membership == "join" or .content.membership == "invite")) | .state_key] | sort == ([$a, $p] | sort))
	' <<<"$state" >/dev/null || fail "workspace room $room is not private as created: $state"
	mx GET "/_matrix/client/v3/directory/list/room/$(jq -rn --arg r "$room" '$r|@uri')" "" |
		jq -e '.visibility == "private"' >/dev/null || fail "workspace room $room is in the room directory"
}

log "Case W1: workspace setup preview and confirm"
ws_say "$CONTROL_ROOM" "!chaz workspace setup"
ws_expect "$CONTROL_ROOM" "workspace confirm op-1"
[[ -z "$(ws_invited Lobby || true)" ]] || fail "the preview created rooms"
[[ -z "$(ws_invited Notifications || true)" ]] || fail "the preview created Notifications"
ws_say "$CONTROL_ROOM" "!chaz workspace confirm op-1"
ws_expect "$CONTROL_ROOM" 'new chat “Notifications” (notifications) — done'
SPACE_ID="$(ws_invited Chaz)" || fail "no Space invitation"
LOBBY_ID="$(ws_invited Lobby)" || fail "no Lobby invitation"
NOTIFICATIONS_ID="$(ws_invited Notifications)" || fail "no Notifications invitation"
ws_join "$SPACE_ID"
ws_join "$LOBBY_ID"
ws_join "$NOTIFICATIONS_ID"
ws_state "$SPACE_ID" | jq -e --arg l "$LOBBY_ID" --arg n "$NOTIFICATIONS_ID" '
	(map(select(.type == "m.room.create"))[0].content.type == "m.space")
	and ([.[] | select(.type == "m.space.child") | .state_key] | sort == ([$l, $n] | sort))' >/dev/null ||
	fail "the Space does not list exactly the Lobby and Notifications"
ws_assert_private "$SPACE_ID" false
ws_assert_private "$LOBBY_ID" true
ws_assert_private "$NOTIFICATIONS_ID" true
NOTIFICATIONS_SESSION="$(sed -E $'s/\x1B\\[[0-9;]*[[:alpha:]]//g' "$BRIDGE_LOG" |
    awk -v room="$NOTIFICATIONS_ID" '/Matrix outbound delivery installed/ && $NF == "room_id=" room {
        for (i=1; i<NF; i++) if ($i ~ /^session_db_id=/) print substr($i, 15)
    }')"
[[ $NOTIFICATIONS_SESSION =~ ^[a-z0-9]+$ ]] || fail "expected one session for Notifications"
ws_say "$NOTIFICATIONS_ID" '!chaz info'
ws_expect "$NOTIFICATIONS_ID" "Session: $NOTIFICATIONS_SESSION"$'\n'"Description: Notifications"
BOT_ROOMS_BEFORE="$(mx GET /_matrix/client/v3/joined_rooms "$AGENT_TOKEN" | jq -ce '.joined_rooms | sort')"
ws_say "$CONTROL_ROOM" '!chaz workspace setup'
ws_expect "$CONTROL_ROOM" "Notifications: https://matrix.to/#/$NOTIFICATIONS_ID"
BOT_ROOMS_AFTER="$(mx GET /_matrix/client/v3/joined_rooms "$AGENT_TOKEN" | jq -ce '.joined_rooms | sort')"
[[ $BOT_ROOMS_AFTER == "$BOT_ROOMS_BEFORE" ]] || fail "repeat setup changed the bot's rooms"
ws_say "$NOTIFICATIONS_ID" '!chaz info'
ws_expect "$NOTIFICATIONS_ID" "Session: $NOTIFICATIONS_SESSION"$'\n'"Description: Notifications"
printf '\033[1;32mPASS\033[0m — workspace setup: preview created nothing; encrypted invite-only Notifications reused the same room and owning-agent session on repeat setup\n' >&2

log "Case W2: the Lobby is command-only"
TURNS_BEFORE="$(stub_requests)"
ws_say "$LOBBY_ID" "hello lobby"
ws_expect "$LOBBY_ID" "The Lobby is command-only"
[[ "$(stub_requests)" -eq "$TURNS_BEFORE" ]] || fail "a Lobby message started a model turn"
for room in "$SPACE_ID" "$LOBBY_ID"; do
	! grep -F "Channel bound to session" "$BRIDGE_LOG" | grep -qF "$room" ||
		fail "the bridge bound a session to workspace room $room"
done
printf '\033[1;32mPASS\033[0m — Lobby: plain text answered with a notice, no model turn, no session for Space or Lobby\n' >&2

log "Case W3: a fresh named chat"
ws_say "$LOBBY_ID" "!chaz chat new Bike repair"
ws_expect "$LOBBY_ID" "(c1) — done"
CHAT_ID="$(ws_invited "Bike repair")" || fail "no chat invitation"
ws_join "$CHAT_ID"
ws_assert_private "$CHAT_ID" true
ws_state "$SPACE_ID" | jq -e --arg c "$CHAT_ID" 'map(select(.type == "m.space.child" and .state_key == $c)) | length == 1' >/dev/null ||
	fail "the Space does not list the chat"
LOBBY_REPLIES="$(probe --dir "$SIGNED_DIR" wire --room "$LOBBY_ID" --sender "$AGENT_MXID")"
ws_say "$CHAT_ID" "workspace chat ping"
ws_expect "$CHAT_ID" "$MARKER room-info-verified"
[[ "$(probe --dir "$SIGNED_DIR" wire --room "$LOBBY_ID" --sender "$AGENT_MXID")" -eq "$LOBBY_REPLIES" ]] ||
	fail "the chat's reply also reached the Lobby"
CHAT_BINDINGS="$(grep -F "Channel bound to session" "$BRIDGE_LOG" | grep -cF "$CHAT_ID")"
[[ $CHAT_BINDINGS -eq 1 ]] || fail "expected one session binding for the chat, found $CHAT_BINDINGS"
printf '\033[1;32mPASS\033[0m — new chat: private, linked from the Space, room facts verified by the stub, replied only here\n' >&2

log "workspace: second chat has independent history and addressed replies"
ws_say "$LOBBY_ID" "!chaz chat new Trip plans"
ws_expect "$LOBBY_ID" "(c2) — done"
OTHER_CHAT_ID="$(ws_invited "Trip plans")" || fail "no second chat invitation"
ws_join "$OTHER_CHAT_ID"
ws_assert_private "$OTHER_CHAT_ID" true
CHAT_REPLIES="$(probe --dir "$SIGNED_DIR" wire --room "$CHAT_ID" --sender "$AGENT_MXID")"
ws_say "$OTHER_CHAT_ID" "workspace sibling ping"
ws_expect "$OTHER_CHAT_ID" "$MARKER"
[[ "$(probe --dir "$SIGNED_DIR" wire --room "$CHAT_ID" --sender "$AGENT_MXID")" -eq "$CHAT_REPLIES" ]] ||
    fail "sibling reply reached the first chat"
! grep -F 'stub_llm: request:' "$WORKSPACE/stub-llm.log" | grep -F 'workspace sibling ping' | grep -qF 'workspace chat ping' ||
    fail "independent chats shared their transcripts"
TURNS_BEFORE="$(stub_requests)"
ws_say "$LOBBY_ID" "!chaz chat rename c1 Winter bike"
ws_expect "$LOBBY_ID" "rename c1 to “Winter bike” — done"
ws_state "$CHAT_ID" | jq -e 'map(select(.type == "m.room.name"))[0].content.name == "Winter bike"' >/dev/null ||
    fail "literal rename did not update Matrix"
ws_say "$LOBBY_ID" "!chaz chat list"
ws_expect "$LOBBY_ID" "c1 “Winter bike”"
[[ "$(stub_requests)" -eq "$TURNS_BEFORE" ]] || fail "literal rename invoked a model"
printf '\033[1;32mPASS\033[0m — workspace siblings: separate transcripts and addressed replies; literal rename/list without a model\n' >&2

log "Case W4: bridge and daemon restarts keep the chat"
kill -TERM "$BRIDGE_PID"
wait_for "bridge to exit" 30 sh -c "! kill -0 $BRIDGE_PID 2>/dev/null"
retire_pid "$BRIDGE_PID"
kill -TERM "$DAEMON_PID"
wait_for "daemon to exit" 30 sh -c "! kill -0 $DAEMON_PID 2>/dev/null"
retire_pid "$DAEMON_PID"
spawn daemon-workspace "$CHAZ_BIN" --config "$DAEMON_CONFIG" daemon
DAEMON_PID="$SPAWNED_PID"
wait_for "daemon after workspace restart" 120 grep -q "daemon ready" "$WORKSPACE/daemon-workspace.log"
spawn bridge-workspace-restarted env RUST_LOG="$BRIDGE_RUST_LOG" "$CHAZ_MATRIX_BIN" --config "$BRIDGE_CONFIG"
BRIDGE_PID="$SPAWNED_PID"
BRIDGE_LOG="$WORKSPACE/bridge-workspace-restarted.log"
wait_for "bridge after workspace restart" 120 grep -q "The client is ready" "$BRIDGE_LOG"
ws_say "$CHAT_ID" "workspace chat after restart"
probe --dir "$SIGNED_DIR" expect --room "$CHAT_ID" --sender "$AGENT_MXID" --contains "$MARKER" \
	--timeout "$REPLY_TIMEOUT" >/dev/null || fail "no chat reply after restarts (see $BRIDGE_LOG)"
ws_say "$LOBBY_ID" "!chaz chat list"
ws_expect "$LOBBY_ID" "c1 “Winter bike”"
! grep -F "Created transport channel session" "$BRIDGE_LOG" | grep -qF "$CHAT_ID" ||
	fail "a replacement session was created for the chat after restart"
[[ "$(mx GET /_matrix/client/v3/joined_rooms "$PUPPET_TOKEN" | jq --arg s "$SPACE_ID" --arg l "$LOBBY_ID" --arg c "$CHAT_ID" \
	'[.joined_rooms[] | select(. == $s or . == $l or . == $c)] | length')" -eq 3 ]] || fail "workspace rooms changed"
[[ -z "$(ws_invited "Winter bike" || true)" ]] || fail "a second chat room was created"
printf '\033[1;32mPASS\033[0m — workspace after bridge + daemon restart: same chat answers, listed once, no replacement session or room\n' >&2

log "workspace: approval stays in its own chat"
LOBBY_REPLIES="$(probe --dir "$SIGNED_DIR" wire --room "$LOBBY_ID" --sender "$AGENT_MXID")"
OTHER_REPLIES="$(probe --dir "$SIGNED_DIR" wire --room "$OTHER_CHAT_ID" --sender "$AGENT_MXID")"
ws_say "$CHAT_ID" "workspace approval probe"
ws_expect "$CHAT_ID" "Tool approval required"
[[ "$(probe --dir "$SIGNED_DIR" wire --room "$LOBBY_ID" --sender "$AGENT_MXID")" -eq "$LOBBY_REPLIES" ]] || fail "approval prompt leaked to Lobby"
[[ "$(probe --dir "$SIGNED_DIR" wire --room "$OTHER_CHAT_ID" --sender "$AGENT_MXID")" -eq "$OTHER_REPLIES" ]] || fail "approval prompt leaked to sibling"
ws_say "$OTHER_CHAT_ID" "!chaz deny"
ws_expect "$OTHER_CHAT_ID" "No pending approval"
ws_say "$CHAT_ID" "!chaz deny"
ws_expect "$CHAT_ID" "$MARKER workspace-approval-denied"
grep -qF 'stub_llm: workspace approval denied' "$WORKSPACE/stub-llm.log" || fail "denial did not reach the requesting turn"
printf '\033[1;32mPASS\033[0m — workspace approvals: prompt and denied final only in intended chat; sibling decision cannot resolve it\n' >&2

log "Case W5: only same-room exact confirmation changes both titles"
ws_name_event() { ws_state "$1" | jq -ce '.[] | select(.type == "m.room.name") | {event_id, name: .content.name}'; }
NAME_BEFORE="$(ws_name_event "$CHAT_ID")"
SIBLING_NAME_BEFORE="$(ws_name_event "$OTHER_CHAT_ID")"
[[ $(jq -r .name <<<"$NAME_BEFORE") == "Winter bike" ]] || fail "missing original Matrix name"
ws_session() {
    sed -E $'s/\x1B\\[[0-9;]*[[:alpha:]]//g' "$BRIDGE_LOG" |
        awk -v room="$1" '/Matrix outbound delivery installed/ && $NF == "room_id=" room {
            for (i=1; i<NF; i++) if ($i ~ /^session_db_id=/) session = substr($i, 15)
        } END { if (session != "") print session }'
}
WORKSPACE_SESSION_ID="$(ws_session "$CHAT_ID")"
[[ $WORKSPACE_SESSION_ID =~ ^[a-z0-9]+$ ]] || fail "could not identify the workspace session before rename"
ws_say "$CHAT_ID" "Rename this chat to Storm commute"
ws_expect "$CHAT_ID" "!chaz chat confirm-rename"
CONFIRMATION="$(sed -n 's/^stub_llm: workspace rename confirmation: //p' "$WORKSPACE/stub-llm.log")"
[[ $CONFIRMATION == '!chaz chat confirm-rename '*" Storm commute" ]] || fail "missing exact rename proposal"
[[ $(ws_name_event "$CHAT_ID") == "$NAME_BEFORE" ]] || fail "tool changed the room name before confirmation"

ws_say "$OTHER_CHAT_ID" "$CONFIRMATION"
ws_expect "$OTHER_CHAT_ID" "no matching rename proposal in this chat"
ws_say "$CHAT_ID" "${CONFIRMATION%Storm commute}Wrong title"
ws_expect "$CHAT_ID" "the title does not match the proposal"
[[ $(ws_name_event "$CHAT_ID") == "$NAME_BEFORE" ]] || fail "denied confirmation changed the room name"
ws_say "$CHAT_ID" '!chaz info'
ws_expect "$CHAT_ID" "Description: Winter bike"

ws_say "$CHAT_ID" "$CONFIRMATION"
ws_expect "$CHAT_ID" "Done: room name changed, session label changed."
[[ $(ws_name_event "$CHAT_ID" | jq -r .name) == "Storm commute" ]] || fail "confirmed Matrix name not visible"
[[ $(ws_name_event "$OTHER_CHAT_ID") == "$SIBLING_NAME_BEFORE" ]] || fail "rename touched the sibling room"
ws_say "$CHAT_ID" '!chaz info'
ws_expect "$CHAT_ID" "Session: $WORKSPACE_SESSION_ID"$'\n'"Description: Storm commute"
ws_say "$CHAT_ID" "$CONFIRMATION"
ws_expect "$CHAT_ID" "no current unconfirmed manager request"
ws_say "$CHAT_ID" "workspace rename continuity ping"
ws_expect "$CHAT_ID" "$MARKER rename-continuity"
printf '\033[1;32mPASS\033[0m — workspace rename: proposal alone and denied confirmation changed neither title; exact confirmation renamed the same room and session; follow-up kept its history\n' >&2

log "Case W6: clear an ordinary room and a managed chat in place"
declare -A clear_rooms=([ordinary]="$CONTROL_ROOM" [managed]="$CHAT_ID")
declare -A replacement
SIBLING_SESSION="$(ws_session "$OTHER_CHAT_ID")"
[[ $SIBLING_SESSION =~ ^[a-z0-9]+$ ]] || fail "could not identify the sibling session"
for kind in ordinary managed; do
    room="${clear_rooms[$kind]}"
    sentinel="pre-clear-$kind-sentinel"
    OLD_EVENT="$(probe --dir "$SIGNED_DIR" send --room "$room" --body "$sentinel")"
    ws_expect "$room" "$MARKER"
    old_session="$(ws_session "$room")"
    [[ $old_session =~ ^[a-z0-9]+$ ]] || fail "could not identify the old $kind session"
    grep -F 'stub_llm: turn:' "$WORKSPACE/stub-llm.log" | grep -F "$sentinel" >/dev/null ||
        fail "the old $kind session did not receive its sentinel"
    CLEAR_EVENT="$(probe --dir "$SIGNED_DIR" send --room "$room" --body '!chaz clear')"
    ws_expect "$room" 'Started a fresh Chaz session:'
    replacement[$kind]="$(ws_session "$room")"
    [[ ${replacement[$kind]} =~ ^[a-z0-9]+$ && ${replacement[$kind]} != "$old_session" ]] ||
        fail "clear did not change the $kind room's session ID"
    # Both original encrypted events must still be readable in this room.
    # Save them for exact event-ID replay through /sync after restarting.
    room_uri="$(jq -rn --arg r "$room" '$r|@uri')"
    for id in "$OLD_EVENT" "$CLEAR_EVENT"; do
        mx GET "/_matrix/client/v3/rooms/$room_uri/event/$(jq -rn --arg id "$id" '$id|@uri')" "$PUPPET_TOKEN" |
            jq -ce --arg id "$id" 'select(.event_id == $id and .type == "m.room.encrypted") | del(.room_id)' ||
            fail "old Matrix event not readable after clear"
    done | jq -cs --arg room "$room" '{room:$room, events:.}' >"$WORKSPACE/clear-$kind-events.json"
done
# Let a non-manager through the login filter for the managed authorization
# check, without weakening the earlier allow-list and encryption probes.
sed -i "s/^    allow_list:.*/    allow_list: \"^($PUPPET_MXID|$STRANGER_MXID)\$\"/" "$BRIDGE_CONFIG"
restart_bridge bridge-after-clear
wait_for "bridge after clear" 120 grep -q "The client is ready" "$BRIDGE_LOG"
for kind in ordinary managed; do
    room="${clear_rooms[$kind]}"
    before="$(probe --dir "$SIGNED_DIR" wire --room "$room" --sender "$AGENT_MXID")"
    mv "$WORKSPACE/clear-$kind-events.json" "$WORKSPACE/clear-replay.json"
    ws_say "$room" "post-clear-$kind-probe"
    ws_expect "$room" "$MARKER clear-$kind"
    [[ ! -f $WORKSPACE/clear-replay.json ]] || fail "sync did not replay the $kind clear and old message"
    ws_say "$room" '!chaz info'
    ws_expect "$room" "Session: ${replacement[$kind]}"
    after="$(probe --dir "$SIGNED_DIR" wire --room "$room" --sender "$AGENT_MXID")"
    [[ $after -eq $((before + 2)) ]] || fail "expected only one reply plus info in the fresh $kind session"
    request_count="$(grep -F 'stub_llm: turn:' "$WORKSPACE/stub-llm.log" | grep -cF "post-clear-$kind-probe")"
    [[ $request_count -eq 1 ]] || fail "expected one turn in the fresh $kind session"
done
[[ $(grep -c 'Matrix event not after clear' "$BRIDGE_LOG") -eq 4 ]] ||
    fail "the bridge's replay guard did not reject both stale events in each room"

STRANGER_DIR="$WORKSPACE/probe-stranger"
probe --dir "$STRANGER_DIR" login --homeserver "$HOMESERVER" --user stranger --password "$STRANGER_PASSWORD"
CHAT_URI="$(jq -rn --arg r "$CHAT_ID" '$r|@uri')"
mx POST "/_matrix/client/v3/rooms/$CHAT_URI/invite" "$PUPPET_TOKEN" "$(jq -nc --arg u "$STRANGER_MXID" '{user_id:$u}')" >/dev/null
mx POST "/_matrix/client/v3/rooms/$CHAT_URI/join" "$STRANGER_TOKEN" '{}' >/dev/null
# The bridge can receive a new member's first encrypted event before its
# cross-signing keys. Prove the command path is ready without retrying clear.
stranger_ready=0
for _ in 1 2 3; do
    probe --dir "$STRANGER_DIR" send --room "$CHAT_ID" --body '!chaz info' >/dev/null
    if probe --dir "$SIGNED_DIR" expect --room "$CHAT_ID" --sender "$AGENT_MXID" \
        --contains "Session: ${replacement[managed]}" --timeout 10 >/dev/null; then
        stranger_ready=1
        break
    fi
done
[[ $stranger_ready -eq 1 ]] || fail "bridge could not decrypt the non-manager's command (see $WORKSPACE/probe.log, $BRIDGE_LOG)"
probe --dir "$STRANGER_DIR" send --room "$CHAT_ID" --body '!chaz clear' >/dev/null
ws_expect "$CHAT_ID" 'only the configured workspace manager can clear this chat'
ws_say "$CHAT_ID" '!chaz info'
ws_expect "$CHAT_ID" "Session: ${replacement[managed]}"$'\n'"Description: Storm commute"
ws_say "$OTHER_CHAT_ID" '!chaz info'
ws_expect "$OTHER_CHAT_ID" "Session: $SIBLING_SESSION"
printf '\033[1;32mPASS\033[0m — clear: new IDs in the same rooms; one reply each with no old context after restart and replay; old Matrix events readable; non-manager refused and sibling unchanged\n' >&2
fi

# A fresh two-peer fixture keeps threaded cases independent of the deliberate
# copied-state rollback above. Both phases remain mandatory for `just e2e`.
if [[ $THREADS -eq 0 ]]; then
	options=(--threaded-only --timeout "$REPLY_TIMEOUT" --transport "$TRANSPORT")
	[[ $KEEP -eq 0 ]] || options+=(--keep)
	[[ $VERBOSE -eq 0 ]] || options+=(--verbose)
	"$HERE/run.sh" "${options[@]}"
	if [[ $TRANSPORT == static-iroh ]]; then
		printf '\033[1;32mPASS\033[0m — full static-Iroh Matrix suite (main and threaded phases)\n' >&2
	fi
fi
