# warp-nano

A from-scratch, single-crate **Rust rewrite of the Warp CLI only** — no Oz,
no GUI — produced with the [NVlabs/nanolize](https://github.com/NVlabs/nanolize)
method: rewrite from scratch, preserve the *selected* behaviors, drop
everything else explicitly, and verify with tests against the real protocol
(mock servers, no captured-fixture fakery). Tests passing here is evidence
for the behaviors covered; it is not a claim of full semantic equivalence
with upstream Warp.

> **How nanolize was used:** the nanolize MCP/toolchain (Python package +
> agent-runner plugins) was not available in the environment this rewrite
> was produced in (no `nanolize` binary, no MCP namespace, no supported
> runner). So the method was executed directly as the coding agent —
> scope selection first, from-scratch rewrite, preserved-behavior checks —
> which is exactly the work nanolize orchestrates. To run the official
> pipeline instead: `uv tool install --python 3.12 git+https://github.com/NVlabs/nanolize.git`
> then invoke `$nanolize <checkout> scope=core unattended=on` from a
> supported agent (Codex/Claude/Gemini/Pi).

Upstream sources consulted (read-only): `warpdotdev/warp`
`crates/warp_cli`, `crates/local_control`, and the dispatch in
`app/src/lib.rs`. License mirrors upstream's workspace license:
**AGPL-3.0-only**.

## Selected scope (preserved)

| Surface | Behavior |
|---|---|
| `warp --warpctrl <args>` and `warpctrl` argv0 mode | Full local-control client: discovery, channel-scoped selection, brokered per-action credentials, loopback `POST /v1/control`, all **84 actions**, pretty/json/ndjson/text output, exit codes 0/1/2 |
| `warp completions <shell>` | Shell completions for the main parser (clap_complete) |
| `warp --warpctrl completions <shell>` | Shell completions for the warpctrl parser |
| `warp --dump-debug-info` | Version/OS/arch/channel debug dump (flag form, as upstream) |
| `warp dump-settings-schema [path]` | Settings JSON schema to stdout or file (subcommand form, as upstream) |
| `warp --print-telemetry-events` | Prints `[]` (this CLI records no telemetry) |
| `warp ui` | Simple interactive terminal menu (list instances, app ping/version, tab list/create, action list, open terminal) driving the same warpctrl actions in the same window |
| `warp term` | Fullscreen nano terminal environment: one real shell PTY, VT-grid rendering with colors, `F2` agent view for the OpenCode backend (see below) |
| `warp --version`, `warp --help`, `warp <cmd> --help` | clap help/version parity for the retained surface |
| Hidden app/worker args | Still *parsed* (`--finish-update`, `--parent-pid`, `--parent-handle`, worker subcommands, server-URL overrides, `--api-key`, `--debug`) like upstream |

### Protocol (identical wire behavior)

1. **Discovery** — owner-only JSON records in
   `$WARP_LOCAL_CONTROL_DISCOVERY_DIR`, else `$XDG_RUNTIME_DIR/warp/local-control`,
   else `~/.warp/local-control`. Records are pruned when malformed or their
   PID is dead; orphan broker sockets/temp files sweep after 60 s.
2. **Authority validation** — enabled records must publish endpoint host
   exactly `127.0.0.1` and a broker filename derived from the instance id;
   anything else is rejected before use. Endpoint+browser are both-or-neither.
3. **Selection** — channel-scoped (see below); `--instance`/`--pid` exact,
   otherwise the single live instance, with `no_instance` /
   `ambiguous_instance` errors otherwise. `instance list` probes each
   candidate with an authenticated `app.ping` and keeps only identity matches;
   an empty result is a successful empty list.
4. **Broker** — per-action credential requested over the instance's Unix
   socket (request JSON, half-close write, read reply). On non-Unix platforms
   this fails closed with `local_control_disabled`, exactly as upstream
   (upstream also does not publish records on Windows yet).
5. **HTTP** — `POST http://127.0.0.1:<port>/v1/control` with
   `Authorization: Bearer <scoped token>`, protocol-v1 envelopes
   (`ResponseEnvelope`/`ErrorResponseEnvelope` handling mirrors upstream).
   Nano uses std `TcpStream` instead of reqwest.

The 84 actions: `instance.*`(2) `app.*`(4) `capability.*`(2) `window.*`(5)
`tab.*`(10) `pane.*`(11) `session.*`(6) `input.*`(2) `theme.*`(6)
`appearance.*`(7) `setting.*`(4) `keybinding.*`(2) `action.*`(2)
`surface.*`(20) `file.open`(1). Block/Auth/Drive/History families do not
exist in the protocol — same as upstream.

## Excluded (explicitly dropped)

| Dropped | What happens instead |
|---|---|
| All Oz subcommands (`agent`, `run`/`task`, `environment`, `secret`, `schedule`, `api-key`, `runner`, `mcp`, `model`, `memory*`, `login`, `logout`, `whoami`, `provider`, `integration`, `federate`, `harness-support`, `artifact`, ...) | clap-style `error: unrecognized subcommand '<name>'`, exit 2 |
| GUI launch (`warp` with no args) | Prints help, exit 0 (mirrors upstream's standalone-CLI-binary path) |
| URL arguments (`warp https://...`) | Error: opening URLs requires the Warp GUI, exit 1 |
| Worker subcommands (`terminal-server`, `minidump-server`, `remote-server-*`, `acp-bridge`, `computer-use-mcp`, `ripgrep-search`) | Parsed (hidden), then clear "not included in warp-nano" error, exit 1 |
| App-side record publication / control server | Not implemented — this is a client only |
| Settings registry | `dump-settings-schema` emits an empty-object schema |
| GPU/windowing in `--dump-debug-info` | Prints build/channel/OS lines only |

Small unavoidable deviations: `--version` falls back to the crate version
instead of upstream's `<unknown>`; help `after_help` text is plain (no ANSI
bold/dim codes — clap's own styling still applies on a TTY); Windows
discovery default also honors `%USERPROFILE%` when `%HOME%` is unset.

## Channels

Upstream channelizes its binaries (stable/preview/dev/local/oss), and
discovery is channel-scoped for safety. This single binary resolves its
channel from, in order: `$WARP_CHANNEL` (`stable|preview|dev|local|warp-oss`,
`oss` accepted as an alias), then argv0 hints (`warpctrl-preview`,
`warp-stable`, ...), defaulting to **`warp-oss`**. So against a Stable
Warp install: `WARP_CHANNEL=stable warp --warpctrl instance list`.

## Usage

```bash
cargo build --release            # produces target/release/warp(.exe)

# Control a running Warp app (scripting must be enabled in the app):
./target/release/warp --warpctrl instance list
./target/release/warp --warpctrl app ping
./target/release/warp --warpctrl app version
./target/release/warp --warpctrl tab create
./target/release/warp --warpctrl tab list
./target/release/warp --warpctrl action list
./target/release/warp --warpctrl action inspect surface.settings.open
./target/release/warp --warpctrl --output-format json app ping

# Or symlink/copy the binary as `warpctrl` and drop the flag.

# Interactive terminal menu:
./target/release/warp ui

# Main CLI surface:
./target/release/warp --help
./target/release/warp completions bash
./target/release/warp --dump-debug-info
./target/release/warp dump-settings-schema > schema.json
```

## Nano terminal (`warp term`)

A Warp-like terminal, nano-style: fullscreen TUI in your current terminal
window, one real shell on a PTY (ConPTY on Windows — `pwsh` →
`powershell` → `cmd`; `$SHELL` on Unix), VT100 grid rendering with ANSI
colors, in the **OG Warp Dark** theme (see `src/theme.rs`: upstream's
`dark_theme()` — bg `#050505`, fg `#FFFFFF`, accent `#19AAD8` — plus its
`surface_1..4`/text-opacity ramp and `DARK_MODE_*` ANSI palettes, which
indexed ANSI colors are remapped through), with command-block accent bars
(theme accent = running block, hint grey = finished block; bold typed
commands, heuristic prompt detection). There are no tabs: one shell per
`warp term`. Keys: type to the shell, `Ctrl+D` exits `warp term`, `F2`
toggles between the shell view and the **agent view**, mouse wheel /
`PgUp`/`PgDn` scroll (the shell's own scrollback, or the transcript in
the agent view).

The bordered **prompt box** at the bottom mirrors the Warp Agent CLI rich
input: it starts focused (just type — there is no `Ctrl+P` toggle;
`Esc` toggles between prompt and shell typing) with a real text cursor
(arrows, Home/End, `Ctrl+A/E/K/U/W`, ↑/↓ history). Backend events are
shown live as OpenCode emits them (completed text parts, tool updates,
per-step usage), and the token count is OpenCode's own per-step
`input+output+reasoning+cache` summed — live during the turn and exact
in the `:: Ns · tokens` footer. Enter sends to the **OpenCode
CLI backend** (`opencode run --format json`, session resumed across turns)
and switches to the full-width **agent view** — a Warp-style timeline with
`❯` user rows, dim `Thought for Ns` rows, `✓` tool steps (`Ran \`…\``,
`Read …`, `Grepped for …, N matching files`) and a `:: Ns · tokens` footer
per turn (mouse wheel / PgUp/PgDn scroll — new output no longer yanks a
scrolled-up view to the bottom; assistant text is Markdown-rendered:
bold/italic/code/headings/lists/quotes/tables; reasoning text streams
live when a backend emits it in plaintext — providers that encrypt
reasoning show token counts only; `F2` flips back to the shell view, which keeps
running). Warp-like frontend, OpenCode backend; override the binary/model
with `WARP_NANO_OPENCODE_BIN` / `WARP_NANO_MODEL`.

Rich-input interactions, as in Warp: a leading `!` runs the line in the
shell (rendered as a slate chip, with a green `Shell mode`
line under the box; otherwise `Agent mode`), `@` opens a file-mention
picker over the box (↑/↓ + Tab/Enter, lavender selection, `File`/`Dir`
column), and `/` opens the command picker — `/mode [agent|shell]`,
`/clear`, `/new`, `/model`, `/help`, `/exit` run locally instead of being
sent to the agent. `Esc` dismisses the picker, then returns focus to the
shell. On startup the welcome overlay shows project path,
AGENTS.md/skills status, and MCP status over blank rows.
Exits when the shell exits (or on `Ctrl+D`).
Deliberate cuts vs Warp: text-grid rendering inside your terminal window
(no separate GUI window/GPU), heuristic block detection (no exit codes or
durations, no block selection/copy), no tabs and no split panes (the agent
view replaces the shell view while it is open), no account/cloud features.

Rendering is flicker-free by construction: a frame is drawn into a scratch
buffer, split into chunks that each start with an absolute cursor move,
and only chunks that differ from the previous frame are written — inside a
synchronized-output block (`ESC[?2026h`/`l`). Idle frames write nothing;
a scroll rewrites just the transcript rows. The rendered transcript
(Markdown/wrap pass) is cached and redone only when text or width changes.

## Development

```bash
cargo test
```

- 58 unit tests: catalog (84 actions), wire shapes, RFC 3339/UUID helpers,
  discovery scan/prune/authority, selection, HTTP mock-server client,
  warpctrl parsing/selectors/rendering/mode mapping.
- 16 binary tests (`tests/cli.rs`): help/version/completions, empty-instance
  contracts in pretty/json/ndjson, no-Oz rejection, dump commands, worker
  and URL exclusions.
- 3 end-to-end mock-instance tests (`tests/mock_instance.rs`, Unix only —
  the broker is a Unix socket, fail-closed elsewhere as upstream): fake
  discovery record + broker + `/v1/control` server driven by the real
  binary, including identity-mismatch filtering.

Layout: `src/main.rs` (dispatch + warp parser) · `src/control.rs`
(warpctrl clap tree + command mapping + output) · `src/client.rs`
(broker + loopback HTTP) · `src/discovery.rs` (records/selection) ·
`src/proto.rs` (envelopes/params/errors) · `src/catalog.rs` (84 actions) ·
`src/term.rs` (PTY shell + agent view TUI) · `src/theme.rs` (OG Warp Dark
theme tokens shared by `warp term` and the `warp ui` menu).
Dependencies: `clap`, `clap_complete`, `serde`, `serde_json` for the CLI;
`crossterm`, `portable-pty`, `vt100` for the terminal — no async runtime,
no reqwest/chrono/uuid/thiserror (hand-rolled std equivalents).
