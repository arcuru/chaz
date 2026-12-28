# Changelog

All notable changes to this project will be documented in this file.

## Unreleased

### Breaking Changes

- The TUI no longer opens or creates a session named `tui` at launch. A plain
  `chaz` opens the session hub and creates nothing; **New session** creates and
  opens one. `chaz "PROMPT"` creates one new session with the prompt pre-filled
  (still unsent), and `--session NAME` now also works without `--print`,
  reopening or creating that named session. Closing the last conversation view
  returns to the hub instead of being refused; closing never deletes a session.
  Existing sessions named `tui` are left as ordinary sessions.
  Settings now opens with `Ctrl+S` instead of `Ctrl+,`; `Ctrl+H`/`Ctrl+L`
  switch to the previous/next tab instead of `Ctrl+PageUp`/`Ctrl+PageDown`.

- CLI arguments now follow `claude` / `pi` conventions. The TUI is the default
  when no other mode is selected; `--tui` and `--cli` are removed.
  - `chaz` → TUI (previously launched the Matrix bridge). When the
    `matrix:` block is configured, the Matrix bridge also runs in the
    background alongside the TUI — a TUI user and Matrix room users can
    drive the same hosted session concurrently.
  - `chaz "<prompt>"` → TUI with the input box pre-filled
  - `chaz -p "<prompt>"` (alias `--print`) → one-shot CLI; replaces `--cli`
  - `chaz --no-tui` → headless: Matrix is the only bridge, no TUI.
    Replaces the prior `--matrix` flag.
  - `chaz --no-matrix` → TUI only; suppresses the background Matrix bridge
    even when configured.
  - `--session NAME` still pairs with `-p` for find-or-create session reuse
- `chaz --no-tui` rejects a positional prompt rather than silently ignoring
  it (background bridges take input from their transport, not the CLI).
- The ReAct loop no longer caps tool iterations. A turn keeps calling tools
  until the model replies without a tool call, matching Pi's agent loop. The
  forced no-tools summary after `max_iterations`, the repeated-call loop
  detector, and the no-tools retry after a provider failure are removed; a
  provider failure after bounded retries now fails the turn. `max_iterations`
  is kept only as the nested spawn-depth ceiling (default 10), and the TUI
  agent settings page now labels it "spawn depth".
- Renamed `max_iterations` to `max_spawn_depth` in config, commands, and
  `spawn_worker`. The old config field is ignored, with no alias or migration;
  set `max_spawn_depth` explicitly to retain a non-default ceiling.
- Tool HTTP requests (`web_fetch` and WASM tools) no longer follow redirects.
  Following one bypassed the network grant: an allowed URL answering `302`
  could send the request to a path, host, or private address the grant
  denies. A 3xx response is now returned as-is; `web_fetch` reports its
  `Location`, and fetching that URL is a new request checked against the grant.
- Matrix bridges using an Eidetica service connection now open settings by exact
  database root and no longer discover or reseed them at startup. Before the
  first start, upgrade restart, or restart after changing a login password or
  per-login filter, stop all bridges on the account (including Discord) and run
  `chaz-matrix -c FILE settings init`. Top-level filter changes alone don't
  require reseeding. See the [service settings guide](docs/src/user_guide/bridges.md#matrix-service-settings-initialize-once-restart-by-id)
  for exact-root repair and interrupted creation recovery. #333
- `chaz -p --session NAME` no longer runs turns for other sessions. Each launch
  used to adopt every earlier session whose last reply came from an Agent it
  had not loaded (the one-shot loads only the named session's Agents), read
  that reply as a queued prompt, and answered it with the default Agent — one
  billed, misrouted call per earlier session per launch, and a stranger's
  reply appended to each. A one-shot now adopts only the session it was asked
  to run.

## [0.3.0](https://github.com/arcuru/chaz/compare/v0.2.0...v0.3.0) - 2024-10-25

### Other

- set headjack dep to the released version

## [0.2.0] - 2024-04-07

### Bug Fixes

- Update the prompts
- Improve the summarizations
- Only use the most recent model command
- Expose the aichat-git package for any consumers
- Hide the party command as an easter egg
- Handle tilde safely

### Features

- Support a separate aichat config directory
- Add room renaming
- Add a clear command to reset the session
- Parse the default model from aichat --info
- Allow passing files to the models
- Adding a systemd service config for home-manager
- Checking in aichat-git for the nix build
- Make the state directory configurable
- Send the userid to the callbacks

### Miscellaneous Tasks

- Bump the version to v0.2.0
- Split out headjack

### Styling

- Adjust some of the responses in listing/setting models
- Cleanup some comments/error messages
- Formatting
- Major refactor into a matrix bot framework
- Refactoring out the list command for reuse

## [0.1.0] - 2024-03-23

### Bug Fixes

- Formatting

### Documentation

- Add basic README

### Features

- Initialization from examples
- Add ollama backend
- Use a config file for login info
- Add context to the ollama requests
- Add model configuration to config file
- Use aichat as the chat backend

### Miscellaneous Tasks

- Release v0.1.0

### Eat

- Add in session persistence from the examples

<!-- generated by git-cliff -->
