# Sourced by run.sh --history-only; both peers and all credentials are disposable.
mx() {
	local method="$1" path="$2" token="${3:-}" body="${4:-}"
	local args=(-fsS --max-time "$CURL_MAX_TIME" -X "$method" -H 'Content-Type: application/json')
	[[ -n $token ]] && args+=(-H "Authorization: Bearer $token")
	[[ -n $body ]] && args+=(-d "$body")
	curl "${args[@]}" "$HOMESERVER$path"
}

history_login() {
	mx POST /_matrix/client/v3/login "" "$(jq -nc --arg u "$1" --arg p "$2" \
		'{type:"m.login.password",identifier:{type:"m.id.user",user:$u},password:$p}')" |
		jq -er .access_token
}
puppet="$(history_login puppet "$PUPPET_PASSWORD")"
stranger="$(history_login stranger "$STRANGER_PASSWORD")"
room="$(mx POST /_matrix/client/v3/createRoom "$puppet" "$(jq -nc \
	--arg agent "$AGENT_MXID" --arg stranger "$STRANGER_MXID" \
	'{preset:"trusted_private_chat",is_direct:true,invite:[$agent,$stranger]}')" | jq -er .room_id)"
path="$(jq -rn --arg room "$room" '$room|@uri')"
mx POST "/_matrix/client/v3/join/$path" "$stranger" '{}' >/dev/null
say() {
	mx PUT "/_matrix/client/v3/rooms/$path/send/m.room.message/history-$1" "$2" \
		"$(jq -nc --arg body "$3" --arg bot "$AGENT_MXID" --arg addressed "${4:-no}" \
			'{msgtype:"m.text",body:$body} + (if $addressed == "yes" then {"m.mentions":{user_ids:[$bot]}} else {} end)')" >/dev/null
}
say 0 "$puppet" 'fixture-before-clear-never-readable'
say 1 "$puppet" '!chaz clear'

journal="$WORKSPACE/provider-journal"
log 'provisioning disposable direct Matrix history root'
binding="$(HOME="$FIXTURE_HOME" "$HISTORY_FIXTURE_BIN" "$DAEMON_CONFIG" "$BRIDGE_CONFIG" \
	"$AGENT_MXID" "$room" "$BRIDGE_KEY" "$journal" 2>>"$WORKSPACE/bringup.log")" || fail 'direct root provisioning failed'
jq -e '.resource.operation == "matrix__history"' <<<"$binding" >/dev/null
printf '\nmatrix_history: %s\n' "$binding" >>"$DAEMON_CONFIG"
printf '\nmatrix_history_serving: %s\n' "$(jq -nc --argjson b "$binding" --arg p "$journal" '{binding:$b,journal:$p}')" >>"$BRIDGE_CONFIG"

spawn daemon "$CHAZ_BIN" --config "$DAEMON_CONFIG" daemon
history_daemon="$SPAWNED_PID"
wait_for daemon 90 grep -q 'daemon ready' "$WORKSPACE/daemon.log"
spawn bridge "$CHAZ_MATRIX_BIN" --config "$BRIDGE_CONFIG"
history_bridge="$SPAWNED_PID"
wait_for bridge 120 grep -q 'The client is ready' "$WORKSPACE/bridge.log"
joined() {
	mx GET "/_matrix/client/v3/rooms/$path/joined_members" "$puppet" |
		jq -e --arg bot "$AGENT_MXID" '.joined|has($bot)'
}
wait_for 'exact bot room join' 90 joined
# The stranger is visible to the bot's room-history API but does not pass the
# live bridge allowlist. Send these after join to exercise live-room history reads.
say 2 "$stranger" 'fixture-history-older-neighbor'
say 3 "$stranger" 'fixture-history-needle'
say 4 "$stranger" 'fixture-history-newer-neighbor'
say 5 "$stranger" 'fixture-history-decoy'
say 6 "$puppet" "$AGENT_MXID matrix history fixture search" yes

replies() {
	mx GET "/_matrix/client/v3/rooms/$path/messages?dir=b&limit=25" "$puppet" |
		jq -r --arg bot "$AGENT_MXID" --arg body "$1" '[.chunk[]|select(.sender==$bot and .content.body==$body)]|length'
}
wait_history_reply() {
	for _ in $(seq 1 90); do
		if grep -q '^stub_llm: matrix history fixture rejected:' "$WORKSPACE/stub-llm.log"; then
			grep '^stub_llm: matrix history fixture rejected:' "$WORKSPACE/stub-llm.log" >&2
			fail 'stub did not accept the history exchange'
		fi
		[[ $(replies "$1") -eq 1 ]] && return
		sleep 0.5
	done
	fail "no unique fixture result in Matrix: $1"
}
wait_history_reply 'matrix history fixture ok'
# A normal reply is the only send. The claimed extra-turn negative is paired
# with actual observed requests: one initial round and three tool rounds.
[[ $(grep -c '^stub_llm: request:.*matrix history fixture search' "$WORKSPACE/stub-llm.log") -eq 4 ]] || fail 'unexpected model round count'
[[ $(grep -c '^stub_llm: turn:.*matrix history fixture search' "$WORKSPACE/stub-llm.log") -eq 1 ]] || fail 'history caused a new turn'
! grep -q '^stub_llm: request:.*fixture-history-' "$WORKSPACE/stub-llm.log" || fail 'history appeared as a live Message'
printf '\033[1;32mPASS\033[0m — direct Matrix history: later-page search and surrounding read, one original turn and one room reply\n' >&2

# A visible marker bounds the read even when its sender is not allowed to
# execute the clear command. Keep the fixed root for the remaining probes.
say 7 "$stranger" '!chaz clear'
say 8 "$puppet" "$AGENT_MXID matrix history fixture boundary" yes
wait_history_reply 'matrix history fixture controls ok'
[[ $(grep -c '^stub_llm: request:' "$WORKSPACE/stub-llm.log") -eq 7 ]] || fail 'history controls caused an extra model round'
[[ $(grep -c '^stub_llm: turn:' "$WORKSPACE/stub-llm.log") -eq 2 ]] || fail 'history controls caused an extra turn'
[[ $(replies 'matrix history fixture ok') -eq 1 ]] || fail 'history caused an extra reply'
printf '\033[1;32mPASS\033[0m — direct Matrix history: clear stops the search and a foreign cursor is unavailable\n' >&2

printf 'cancel\n' >"$WORKSPACE/hold-history"
say 9 "$puppet" "$AGENT_MXID matrix history fixture cancel" yes
wait_for 'cancel fetch actually started' 20 grep -q 'history request held: cancel' "$WORKSPACE/history-proxy.log"
say 10 "$puppet" '!chaz stop'
wait_for 'daemon cancellation' 15 grep -q 'User stop reached the running turn' "$WORKSPACE/daemon.log"
rm "$WORKSPACE/hold-history"
wait_for 'cancelled fetch released' 10 grep -q 'history request released: cancel' "$WORKSPACE/history-proxy.log"
wait_for 'cancelled history paired' 10 grep -q 'Fixed Matrix history query unavailable.*Cancelled' "$WORKSPACE/daemon.log"

printf 'timeout\n' >"$WORKSPACE/hold-history"
say 11 "$puppet" "$AGENT_MXID matrix history fixture timeout" yes
wait_for 'timeout fetch actually started' 20 grep -q 'history request held: timeout' "$WORKSPACE/history-proxy.log"
kill -TERM "$history_bridge"
wait_for 'disposable bridge exit' 12 sh -c '! kill -0 "$1" 2>/dev/null' _ "$history_bridge"
retire_pid "$history_bridge"
rm "$WORKSPACE/hold-history"
# Reopen the actual daemon during the signed pending wait, with no provider
# online to fill it. No original model request or history fetch can be replayed.
kill -KILL "$history_daemon"
wait_for 'disposable daemon crash' 8 sh -c '! kill -0 "$1" 2>/dev/null' _ "$history_daemon"
retire_pid "$history_daemon"
spawn daemon-resumed "$CHAZ_BIN" --config "$DAEMON_CONFIG" daemon
wait_for 'reopened daemon' 25 grep -q 'daemon ready' "$WORKSPACE/daemon-resumed.log"
wait_for 'same-attempt wait resumed' 20 grep -q 'Resuming checkpointed tool wait' "$WORKSPACE/daemon-resumed.log"
wait_for 'original deadline observed' 40 grep -q 'Fixed Matrix history query unavailable' "$WORKSPACE/daemon-resumed.log"
spawn bridge-resumed "$CHAZ_MATRIX_BIN" --config "$BRIDGE_CONFIG"
wait_for 'reopened bridge' 25 grep -q 'The client is ready' "$WORKSPACE/bridge-resumed.log"
wait_history_reply 'matrix history fixture timeout ok'
[[ $(grep -c '^stub_llm: request:' "$WORKSPACE/stub-llm.log") -eq 10 ]] || fail 'cancelled or expired wait dispatched an unexpected model round'
[[ $(grep -c '^stub_llm: turn:' "$WORKSPACE/stub-llm.log") -eq 4 ]] || fail 'restart or cancellation replayed a turn'
bot_posts="$(mx GET "/_matrix/client/v3/rooms/$path/messages?dir=b&limit=50" "$puppet" |
	jq -r --arg bot "$AGENT_MXID" '[.chunk[]|select(.sender==$bot and .type=="m.room.message")]|length')"
[[ $bot_posts -eq 4 ]] || fail "expected three turn replies and one stop notice; got $bot_posts posts"
printf '\033[1;32mPASS\033[0m — direct Matrix history: active cancellation sends no result to the model; reopened exact wait reports the original deadline without replay\n' >&2

# An authorized clear takes the normal replacement path; do not silently
# transfer the fixed binding to the new session.
say 12 "$puppet" '!chaz clear'
fresh_session() {
	mx GET "/_matrix/client/v3/rooms/$path/messages?dir=b&limit=10" "$puppet" |
		jq -e --arg bot "$AGENT_MXID" --arg old "$(jq -er .session <<<"$binding")" '
			.chunk[] | select(.sender == $bot) | .content.body // "" |
			select(startswith("Started a fresh Chaz session: ") and (contains($old) | not))' >/dev/null
}
wait_for 'clear rotated the fixed room to a fresh session' 25 fresh_session
say 13 "$puppet" "$AGENT_MXID matrix history fixture rotated" yes
wait_history_reply 'matrix history fixture rotation ok'
[[ $(grep -c '^stub_llm: request:' "$WORKSPACE/stub-llm.log") -eq 11 ]] || fail 'rotation dispatched an unexpected model round'
printf '\033[1;32mPASS\033[0m — direct Matrix history: authorized clear replaces the session without transferring the fixed history tool\n' >&2
