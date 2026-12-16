# Chaz Development Commands
# Run `just` to see available recipes

alias b := build
alias t := test

[private]
default:
    @just --list

# =============================================================================
# Development Workflows
# =============================================================================

# Quick development feedback (build + test + lint)
dev:
    just build
    just test
    just lint clippy

# Run automatic fixes (clippy fix + nix fixes + format)
fix:
    cargo clippy --fix --allow-dirty --all-targets --allow-no-vcs -- -D warnings
    statix fix .
    deadnix --edit .
    just fmt

# =============================================================================
# Building
# =============================================================================

# Build the project (debug or release)
build mode='debug':
    cargo build --all-targets {{ if mode == "release" { "--release" } else { "" } }} --quiet

# =============================================================================
# Testing
# =============================================================================

# Run tests: [filter] or bare
test *args='':
    cargo test {{ args }}

# Hermetic Linux PTY lifecycle test of the real TUI (stdlib Python via uv)
tui-pty:
    cargo build --quiet --bin chaz --example tui_fixture --example tui_service_fixture
    uv run --no-project dev/tui-pty/test_startup.py
    uv run --no-project dev/tui-pty/test_lifecycle.py
    uv run --no-project dev/tui-pty/test_interactions.py
    uv run --no-project dev/tui-pty/test_forks.py
    uv run --no-project dev/tui-pty/test_jobs.py
    uv run --no-project dev/tui-pty/test_worker_compatibility.py
    uv run --no-project dev/tui-pty/test_workers.py
    uv run --no-project dev/tui-pty/test_telemetry.py

# Cross-service session handoff against two disposable local owners
e2e-service:
    cargo run --locked -p chaz --example service_peers

# Matrix bridge end-to-end test against a throwaway homeserver
e2e *args='':
    cargo build --quiet --features chaz-core/e2e-iroh --bin chaz --bin chaz-matrix --example e2ee_probe --example matrix_history_fixture --example iroh_ticket_probe
    nix develop .#e2e --command dev/matrix-e2e/run.sh {{ args }}

# Matrix key-maintenance CLI acceptance against disposable Synapse (no models)
e2e-keys:
    cargo build --quiet --bin chaz-matrix --example key_management_probe
    nix develop .#e2e --command dev/matrix-e2e/run-key-management.sh

# =============================================================================
# Coverage
# =============================================================================

# Generate code coverage report (lcov + html into ./coverage/)
coverage:
    # Match Nix's whole-binary LLVM budget and coverage-runner parallelism.
    cargo tarpaulin --workspace --output-dir coverage --out lcov --out html --engine llvm --timeout 900 --skip-clean \
        --exclude-files 'target/*' --exclude-files 'target-test/*' -- --test-threads=8

# =============================================================================
# Linting (Static Analysis)
# =============================================================================

# Run linter(s): clippy, audit, statix, deadnix, all
lint +tools='clippy audit statix deadnix':
    #!/usr/bin/env bash
    set -e
    for tool in {{ tools }}; do
        case "$tool" in
            clippy)
                echo "=== Running clippy ==="
                cargo clippy --all-targets -- -D warnings
                ;;
            audit)
                echo "=== Running audit (cargo-deny) ==="
                cargo deny --config .config/deny.toml check
                ;;
            statix)
                echo "=== Running statix ==="
                statix check .
                ;;
            deadnix)
                echo "=== Running deadnix ==="
                deadnix --fail .
                ;;
            all)
                just lint clippy audit statix deadnix
                ;;
            *)
                echo "Unknown linter: $tool"
                echo "Options: clippy, audit, statix, deadnix, all"
                exit 1
                ;;
        esac
    done

# =============================================================================
# Formatting
# =============================================================================

# Run formatters: (default), check
fmt mode='':
    #!/usr/bin/env bash
    set -e
    case "{{ mode }}" in
        check)
            cargo fmt --all -- --check
            alejandra . --check --quiet
            prettier --check . --log-level warn
            ;;
        *)
            cargo fmt --all
            alejandra . --quiet
            prettier --write . --log-level warn
            ;;
    esac

# =============================================================================
# Documentation
# =============================================================================

# Documentation commands: build, serve, test
doc action='build':
    #!/usr/bin/env bash
    set -e
    case "{{ action }}" in
        build)
            mdbook build docs
            ;;
        serve)
            mdbook serve docs --open
            ;;
        test)
            mdbook test docs
            ;;
        *)
            echo "Unknown action: {{ action }}"
            echo "Options: build, serve, test"
            exit 1
            ;;
    esac

# =============================================================================
# CI
# =============================================================================

# Run CI locally: local (default), nix
ci mode='local':
    #!/usr/bin/env bash
    set -e
    case "{{ mode }}" in
        local)
            just fix
            just lint
            just build
            just test
            ;;
        nix)
            just nix full
            ;;
        *)
            echo "Unknown mode: {{ mode }}"
            echo "Options: local, nix"
            exit 1
            ;;
    esac

# =============================================================================
# Nix
# =============================================================================

# Nix commands: build, check, full
nix action='check':
    #!/usr/bin/env bash
    set -e
    case "{{ action }}" in
        build)
            nix build
            ;;
        check)
            nix-fast-build --no-link --skip-cached ${CI:+--no-nom}
            ;;
        full)
            just nix check
            nix build --no-link
            ;;
        *)
            echo "Unknown action: {{ action }}"
            echo "Options: build, check, full"
            exit 1
            ;;
    esac
