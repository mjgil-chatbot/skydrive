# skydrive

Minimal desktop **eyes & hands** for [rust-chatbot](https://github.com/mjgil-chatbot/rust-chatbot): a persistent
single-writer daemon plus a thin stdio MCP bridge. It reads the screen and injects
mouse/keyboard input on macOS and Linux (X11). No LLM, no speech, no audio, no network
listener, no telemetry, no UI app beyond a tiny status HUD.

* License: **0BSD** (`LICENSE`). Specification: [`SPEC.md`](SPEC.md).
* Binary: single file, ~3 MB stripped, links only OS frameworks (no runtime deps).

## Install & wire into rust-chatbot

```sh
cargo build --release
# Install atomically (new inode): overwriting a *running* ad-hoc-signed binary in place
# leaves macOS rejecting the path with SIGKILL "Code Signature Invalid".
cp target/release/skydrive ~/.local/bin/skydrive.new && mv ~/.local/bin/skydrive.new ~/.local/bin/skydrive
~/.local/bin/skydrive mcp --print-config     # ready-to-paste mcpServers entry
python3 /path/to/rust-chatbot/scripts/setup-mcp.py  # fans out to .mcp.json, Codex and Agy sidecars
```

`~/.rust-chatbot/.mcp.json` gets one top-level entry:

```json
{ "mcpServers": { "skydrive": { "command": "$HOME/.local/bin/skydrive", "args": ["mcp"] } } }
```

The rust-chatbot skill is mirrored in this repo at `skills/skydrive/SKILL.md` (register it
in a rust-chatbot checkout's `skills/registry.json`).

## Run

```sh
skydrive daemon start            # idempotent; the MCP bridge also auto-starts it
skydrive daemon status --json
skydrive observe --json --out /tmp/shot.png
skydrive act '{"click":{"target":{"ref":"e12"}}}'
skydrive events --jsonl --after 0
skydrive record start; skydrive observe --json; skydrive record stop
skydrive replay <id-or-dir> --json
skydrive doctor --json
skydrive self-check --json       # strictly offline, no capture
skydrive daemon stop --final     # the ONLY stop path
```

`skydrive daemon install` writes a LaunchAgent (macOS) or systemd user unit (Linux)
with `KeepAlive`/`Restart=always`.

## Behaviour guarantees

* **One stop path.** Only `skydrive daemon stop --final` ends the daemon. `SIGTERM`,
  `SIGINT`, `SIGHUP` are ignored; client disconnects, failed actions, permission loss,
  HUD failure and idle time never stop it. After a `SIGKILL`, the next tool call
  auto-starts a fresh daemon (stale socket is unlinked).
* **No confirmation/approval/pause state.** Actions execute; outcomes land in the event
  ring (last 512 facts) and recordings.
* **Degraded, not dead.** Missing Screen Recording / Accessibility, missing display,
  missing Linux AT-SPI or a failed HUD are reported in `degraded` and `session_status`.
* **Coordinates (SPEC §5).** Screenshot pixels, normalized `[0,1]`, element refs from the
  most recent observe, or an ROI inside the image. One resolver, one unit space.
* **Refs are checked.** Before dispatching a ref action the daemon re-reads the element
  and refuses with `element_changed` if its role/bounds moved.
* **Bounded & cancellable.** A batch (`update`) is ≤ 12 steps and ≤ 25 s; steps past the
  bound get a typed `timeout`. A failed step does not abort the batch unless
  `stop_on_error: true`. `session_stop` cuts an in-flight batch immediately (remaining
  steps report `cancelled by session_stop`) and releases held keys/buttons.
* **Observation formats.** `format: "png"` (default) or `"jpeg"`; `max_size` downscales
  and reports `source_width/height`; `roi` returns exactly the ROI with `roi_origin`.
* **Annotations.** `overlay_annotate` draws click-through shapes on the primary display
  (circle / box / arrow; coordinates in primary-monitor screenshot pixels, or
  `"space":"norm"`); `auto_clear_ms` and `hover_to_clear` clear them; `shapes: []` clears.
* **Logging.** `runtime.log = "off" | "stderr" | "file:<path>"` (`SKYDRIVE_LOG` and
  `daemon start --log <spec>` override); stdout stays JSON-RPC-only for `mcp`.
* **Recording never blocks.** Bounded queue, background writer; dropped frames are
  counted (`dropped`) instead of stalling an action. Typed text is redacted to
  `{text_len}` unless `record.include_text = true`. Replay never injects input.
* **Privacy.** HUD and `exclude_apps` windows are excluded from captures; the daemon
  never writes into `~/.rust-chatbot/`; recordings stay local.

## Tool surface (8, unprefixed)

`desktop_observe`, `desktop_act`, `session_status`, `session_stop`, `session_resume`,
`overlay_annotate`, `record_start`, `record_stop`.

## Platform support

| Platform | Capture | Input | Semantics (elements) |
|---|---|---|---|
| macOS 14+ | ScreenCaptureKit (`SCScreenshotManager`, HUD/self excluded) | CGEvent (mouse, keyboard, unicode typing), AX `press`/`focus` | AXUIElement walk of the focused window |
| Linux X11 | `GetImage` on the root window | XTest (mouse, keyboard, scroll) | not implemented yet (`accessibility_denied`) |
| Linux Wayland (no X11) | — | — | `no_display` |
| Test / CI | `SKYDRIVE_BACKEND=fake` deterministic backend | recorded to `SKYDRIVE_FAKE_LOG` | fixture JSON |

Permissions: grant **Screen Recording** and **Accessibility** to the `skydrive` binary
itself (the daemon), not to the terminal.

## Configuration (`config.toml`, optional)

`~/.config/skydrive/config.toml` (macOS: `~/Library/Application Support/skydrive/config.toml`);
`SKYDRIVE_HOME` overrides every path (used by tests).

```toml
[ui]
hud = true                 # false = never create the overlay
hud_style = "pill"         # "pill" | "off"
hud_anchor = "top-right"
[capture]
exclude_self = true
exclude_apps = []          # bundle ids to black out in captures
[input]
type_delay_ms = 0
[runtime]
auto_start = true
log = "off"                # off | stderr | file:<path>
[record]
enabled = false
frames = true
include_text = false
max_bytes = 512_000_000
```

## Tests

```sh
cargo test --release     # unit + 32 socket/MCP/recording/replay integration tests (fake backend)
```

The integration suite spawns the real binary with an isolated `SKYDRIVE_HOME` and the
fake backend: daemon lifecycle, observe/act batches, JPEG/PNG observation, ref drift,
held inputs, `session_stop` batch cancellation, overlay shape parsing, event ring,
recording/replay (including unclean recordings, redaction, unwritable-dir degraded),
log file output, MCP stdio handshake with image content, `kill -9` recovery,
`no_display`, `capture_denied` and doctor permission hints.

## Known limitations (v0.1.0)

* Linux AT-SPI semantics are not implemented (observe returns `accessibility_denied` for
  the element table; capture and XTest input work).
* Wayland capture via the ScreenCast portal is not implemented — a Wayland session
  without X11 reports `no_display`.
* Overlay shapes are drawn on the primary display only.
* Live macOS capture/AX semantics require Screen Recording + Accessibility granted to the
  `skydrive` binary; `skydrive doctor --json` prints the exact remediation hints. The
  daemon runs degraded (never exits) until then.
* The macOS HUD is a small click-through status pill created on the process main thread
  (verified visible live: `hud_visible: true`); if creation fails the daemon reports
  `hud:<reason>` in `degraded` and keeps running.
