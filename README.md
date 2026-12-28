# skydrive

[![License: 0BSD](https://img.shields.io/badge/license-0BSD-blue.svg)](LICENSE)
[![CI](https://github.com/mjgil-chatbot/skydrive/actions/workflows/ci.yml/badge.svg)](https://github.com/mjgil-chatbot/skydrive/actions/workflows/ci.yml)

Repository: <https://github.com/mjgil-chatbot/skydrive>

Minimal desktop **eyes & hands** for [rust-chatbot](https://github.com/mjgil-chatbot/rust-chatbot): a persistent
single-writer daemon plus a thin stdio MCP bridge. It reads the screen and injects
mouse/keyboard input on macOS and Linux (X11). No LLM, no speech, no audio, no network
listener, no telemetry, no UI app beyond a tiny status HUD.

* License: **0BSD** (`LICENSE`). Specification: [`SPEC.md`](SPEC.md).
* Binary: single file, ~3 MB stripped, links only OS frameworks (no runtime deps).

## Install & wire into rust-chatbot

```sh
scripts/setup-local-signing-cert.sh   # once per machine; reuses rust-chatbot-launcher's cert
scripts/install.sh                    # cargo build --release + atomic install + sign + restart
~/.local/bin/skydrive mcp --print-config   # ready-to-paste mcpServers entry
python3 /path/to/rust-chatbot/scripts/setup-mcp.py  # fans out to .mcp.json, Codex and Agy sidecars
```

### macOS permissions & launchd (so skydrive shows up in System Settings)

TCC attributes requests to the *responsible process*: a daemon spawned from a shell
inherits that shell's app identity (e.g. Rust Chatbot.app), so grants made to `skydrive`
would not apply. `scripts/install.sh` therefore installs the LaunchAgent
(`skydrive daemon install` → `launchctl bootstrap gui/$UID …`) and the daemon runs as its
own launchd job with identity `com.rustchatbot.skydrive`.

With the daemon running under launchd:

* `skydrive permissions request` calls `CGRequestScreenCaptureAccess()` and
  `AXIsProcessTrustedWithOptions(prompt=true)` from the daemon itself — macOS opens
  System Settings and adds **skydrive** to *Screen & System Audio Recording* and
  *Accessibility*. The daemon also does this automatically once per installed binary
  when a permission is missing (marker: `~/Library/Application Support/skydrive/permissions_prompted`).
* `skydrive permissions status --json` reports the current grants and remediation hints
  without prompting (`doctor --json` also includes them).
* The LaunchAgent uses `KeepAlive` = `SuccessfulExit: false`: a crash or `kill -9`
  restarts the daemon automatically, while `skydrive daemon stop --final` (clean exit 0)
  unloads the job and stays stopped until the next tool call bootstraps it again.

Verified live on macOS 27: after approving the prompt, `tccd` logs show
`identifier=com.rustchatbot.skydrive … binary_path=$HOME/.local/bin/skydrive`
with `responsiblePID[daemon]`, and both permissions flip to `true` for the daemon.

### macOS signing (keeps System Settings grants)

macOS TCC grants (Screen Recording, Accessibility) are tied to the binary's code
signature and identifier. The default linker ad-hoc signature changes its identifier
(`skydrive-<hash>`) on every build, so every rebuild revokes the grants.

`scripts/install.sh` instead signs with the same persistent self-signed local
certificate rust-chatbot-launcher uses — identity `Rust Chatbot Local Signing`
(override with `RUST_CHATBOT_CODESIGN_IDENTITY`), identifier
`com.rustchatbot.skydrive` — so the designated requirement is stable across rebuilds:

```
designated => identifier "com.rustchatbot.skydrive" and certificate leaf = H"06d3ab..."
```

`scripts/setup-local-signing-cert.sh` delegates to the setup script named by
`RUST_CHATBOT_LAUNCHER_SETUP_SCRIPT` when that file exists (creating the cert in the
login keychain if missing). Switching a machine from
ad-hoc to the certificate changes the designated requirement once: grant Screen
Recording / Accessibility again after the first signed install; later rebuilds keep
them. The installer replaces the binary atomically (`mv` of a new inode) because
overwriting a running signed binary in place makes macOS kill that path with
`Code Signature Invalid`.

`~/.rust-chatbot/.mcp.json` gets one top-level entry:

```json
{ "mcpServers": { "skydrive": { "command": "$HOME/.local/bin/skydrive", "args": ["mcp"] } } }
```

The rust-chatbot skill is mirrored in this repo at `skills/skydrive/SKILL.md` (register it
in a rust-chatbot checkout's `skills/registry.json`).

## Run

```sh
skydrive daemon install          # write + load the LaunchAgent (own TCC identity)
skydrive permissions request     # pop System Settings prompts so skydrive is listed
skydrive permissions status --json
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
* **Element actions verify through AX too.** `press`/`focus` report `landed: true` when
  the pixels change *or* the accessibility state fingerprint changes within 300 ms
  (AXPress of a button that updates another control changes no pixels in the button's
  own bbox), falling back to the pixel check otherwise.
* **Know which app is in front.** Every `desktop_observe` (and `desktop_act` reply / returned
  observation) carries `active_window` (`app`, `name`, `pid`, `title`, `bounds`, `layer`, `source`)
  and `focused_window` (the window the AX walk used). On macOS the resolver prefers the physical
  `CGWindowListCopyWindowInfo` stacking order and cross-checks `AXFocusedApplication` and
  `NSWorkspace.frontmostApplication`; disagreement is reported in `active_window.mismatch` plus
  `degraded: ["semantics:frontmost-mismatch"]` (and `semantics:focus-mismatch` when the walked window
  differs, `semantics:no-focused-element` when `focused` is null).
* **Focus and target apps directly.** `desktop_act` supports `activate_app` / `open_app` (bundle id,
  name, app or pid) which bring an app to the front, wait for its window, and return the resulting
  `active_window`; `desktop_act`'s `app` field activates before the steps; `desktop_observe`'s `app`
  field (CLI `--app`) walks that app's focused/main window and errors loudly if no window matches.
  A `wait` action (`{"ms":n}`, ≤ 2 s) sleeps inside a batch, and `return_observation` waits
  `settle_ms` (default 120 ms, max 2 s) before capturing so the frame reflects the repainted UI.
  Replies publish per-step and total `elapsed_ms`.
* **Fresh frames after actions.** Any `desktop_act` batch invalidates the warm `SCStream`
  frame cache, so a following `desktop_observe` (or `return_observation`) waits for a new
  stream frame (or falls back to a screenshot) instead of returning the pre-action image —
  this used to make two different browser tabs return byte-identical JPEGs.
* **Diagnosable after the fact.** Every event-ring fact is appended to `<data>/events.jsonl`
  (default on, `[runtime] events_log`; ~2 MB rotation, no images or typed text) with
  `active_window`/`focused_window` on observations and `action`/`elapsed_ms` on actions;
  `skydrive events --from-log [--tail N]` prints it.
* **Payload defaults.** `[observe] max_size = [1280, 800]` and `[observe] format = "jpeg"` can set
  small-image defaults for `desktop_observe` / `skydrive observe` (defaults remain full-size PNG).
* **No idle polling loop.** The daemon's main thread blocks on a condvar until the socket
  worker finishes (`stop --final` or a panic), so an idle daemon has no timer wakeups;
  the only periodic thread is the `SCStream` idle watchdog, which runs for at most 6 s
  after the last capture (§19).
* **Fast capture loop.** On macOS the first (cold) observe starts a `SCStream` and takes a
  `SCScreenshotManager` screenshot; subsequent captures within the 6 s idle window convert
  the newest retained streaming `CVPixelBuffer` directly (no shareable-content query, no
  per-call ScreenCaptureKit allocation). An idle watchdog stops the stream so idle CPU
  returns to ~0 %.
* **Bounded & cancellable.** A batch (`update`) is ≤ 12 steps and ≤ 25 s, and each step
  is bounded to ≤ 2 s (typing delays are shortened to fit, `hold` is capped; a step that
  still overruns reports typed `timeout`). A failed step does not abort the batch unless
  `stop_on_error: true`. `session_stop` cuts an in-flight batch immediately (remaining
  steps report `cancelled by session_stop`) and releases held keys/buttons.
* **Observation formats.** `format: "png"` (default) or `"jpeg"`; `max_size` downscales
  and reports `source_width/height`; `roi` returns exactly the ROI with `roi_origin`.
  `include_image: false` skips the capture entirely (text/semantics only — fast, no
  frame buffers, and it still answers when capture is denied).
* **Annotations.** `overlay_annotate` draws click-through shapes (circle / box / arrow)
  on every display that a shape touches — one transparent overlay window per screen;
  coordinates are screenshot pixels of the target monitor (`monitor_id`, default primary)
  or `"space":"norm"`; `auto_clear_ms` and `hover_to_clear` clear them; `shapes: []` clears.
* **Logging.** `runtime.log = "off" | "stderr" | "file:<path>"` (`SKYDRIVE_LOG` and
  `daemon start --log <spec>` override); stdout stays JSON-RPC-only for `mcp`.
* **Multi-display.** `monitor_id` selects the display for `desktop_observe`, `desktop_act`
  and `overlay_annotate`; displays are enumerated live from CoreGraphics, and the HUD
  helper watches the display list and rebuilds its per-display overlay panels on hot-plug
  (verified with a virtual 1600×900 monitor created after the daemon started: observe/ROI
  on the second monitor, and overlay shapes rendered only on the monitor they target).
  `scripts/macos-virtual-display.m` recreates that virtual monitor for testing.
* **HUD (separate helper process).** On macOS the menu-bar status item and the click-through
  overlay windows live in a small `skydrive __hud` helper process that the daemon spawns
  and talks to over stdin with one JSON `HudCommand` per line (`status`, `overlay`,
  `quit`). The capture daemon therefore links no AppKit and keeps a ~7–10 MB physical
  footprint baseline (`vmmap --summary`); if the helper dies or fails to start the daemon
  reports `hud:<reason>` in `degraded` and keeps running. The helper exits when the daemon
  stops (stdin EOF), and the daemon kills it on `stop --final`. Overlay panels are created
  lazily on the first overlay command and dropped (hidden + freed) once the shapes clear.
  Each run-loop tick runs inside its own AppKit autorelease pool, so the autoreleased
  `NSDate`/`NSImage` temporaries created while an overlay is drawn are released on clear:
  the helper holds a ~10–11 MB physical footprint idle, peaks at ~17 MB while an overlay
  is visible, and returns to ~11 MB after it clears (`ps` RSS over-reports macOS processes
  because it counts shared pages). A macOS integration test drives `skydrive __hud`
  through four overlay cycles and asserts the footprint returns within 3 MB of idle.
  Panels are rebuilt when the CoreGraphics display list changes (hot-plug) and only
  re-rendered when their state changes.
* **Replay pacing.** `replay --speed N` paces the text table by recorded timestamps
  (never re-executes input).
* **JPEG from padded BGRA rows.** ScreenCaptureKit's BGRA rows are 64-byte aligned
  (11776 bytes for 2940 px vs 11760 used); JPEG encoding implements `jpeg_encoder::ImageBuffer`
  over the locked pixel buffer so the padded stride is handled row-by-row without packing
  a 22.5 MB contiguous copy (peak RSS for `--format jpeg` dropped from ~63 MB to ~49 MB,
  byte-identical output to the RGBA path).
* **macOS allocator.** The binary uses jemalloc (`dirty_decay_ms:0`) on macOS because
  system malloc caches multi-MB PNG/base64 buffers in its large zone and grew RSS by
  ~5–10 MB per observe even after the buffers were freed.
* **Spec audit (polish).** Checked §6 tool schemas/fields (`text_limit`, `hold`/`release`,
  `session_resume.can_accept_actions`, `session_revision`, `held_inputs`), §10 config keys
  and defaults, §12 CLI flags/`--json`, §15 error codes, and §19 budgets; the only gap
  found was the daemon main-thread polling loop, now replaced by the condvar wait above.
  `doctor.measured` now also publishes `verify_ms` (no-input verifier poll cost: warm
  capture + 320×200 ROI hash) alongside capture/encode/observe/CPU/RSS.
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
| macOS 14+ | Streaming `SCStream` (`SCStreamOutput` delegate, retained BGRA `CVPixelBuffer` exposed lazily — ROI/downscale/hash convert only the rows they need, PNG streams rows straight from the pixel buffer with Sub+fdeflate, JPEG encodes BGRA directly — on-demand start, stopped after 6 s idle) with cold `SCScreenshotManager` fallback/first capture; HUD/self excluded | CGEvent (mouse, keyboard, unicode typing), AX `press`/`focus` | AXUIElement walk of the focused window |
| Linux X11 | `GetImage` on the root window | XTest (mouse, keyboard, scroll) | AT-SPI2 over D-Bus (focused window tree with names/labels/values, `press`=`Action.DoAction`, `focus`=`Component.GrabFocus`) — runtime-verified in a container (`scripts/linux-runtime-test`: Xvfb + GTK3 fixture: press, XTest type, focused value) |
| Linux Wayland (no X11) | — | — | `no_display` |
| Test / CI | `SKYDRIVE_BACKEND=fake` deterministic backend | recorded to `SKYDRIVE_FAKE_LOG` | fixture JSON |
| CI (`.github/workflows/ci.yml`) | `fmt`, `test-linux` (debug + release), `build` (release + CLI smoke), `linux-x11-runtime` (Xvfb + AT-SPI2 + GTK fixture), `wayland-portal-runtime` (mock portal), `test-macos` | — | — |

Permissions: grant **Screen Recording** and **Accessibility** to the `skydrive` binary
itself (the daemon), not to the terminal.

## Configuration (`config.toml`, optional)

`~/.config/skydrive/config.toml` (macOS: `~/Library/Application Support/skydrive/config.toml`);
`SKYDRIVE_HOME` overrides every path (used by tests).

```toml
[ui]
hud = true                 # false = never create the HUD/overlay
hud_style = "menu"         # "menu" (macOS menu-bar status item) | "off"
hud_anchor = "top-right"   # unused by the menu-bar HUD; kept for config symmetry
[capture]
exclude_self = true
exclude_apps = []          # bundle ids to black out in captures
streaming = true           # SCStream during capture bursts (warm ~20 ms, more RSS);
                           # false = per-call screenshots only (~60-110 ms warm)
[input]
type_delay_ms = 0
[runtime]
auto_start = true
log = "off"                # off | stderr | file:<path>
events_log = true          # persist SessionFacts to <data>/events.jsonl
[observe]
max_size = [1280, 800]     # optional window/skydrive observe downscale default
format = "jpeg"            # png (default) | jpeg
[record]
enabled = false
frames = true
include_text = false
max_bytes = 512_000_000
```

## Tests

```sh
cargo test --release     # 49 unit + 70 integration tests (fake backend; the macOS-only HUD helper footprint test skips without a window server)
cargo fmt --all -- --check
```

GitHub Actions runs the tests on Linux in debug and release, the X11 and Wayland runtime
harnesses, a release-binary smoke test, formatting, and the release test suite on macOS.

The integration suite spawns the real binary with an isolated `SKYDRIVE_HOME` and the
fake backend: daemon lifecycle, observe/act batches, JPEG/PNG observation, ref drift,
held inputs, per-step timeout, `session_stop` batch cancellation, overlay shape parsing
and monitor targeting, event ring, recording/replay (including unclean recordings,
redaction, unwritable-dir degraded, `--speed` pacing), log file output, MCP stdio
handshake with image content, `kill -9` recovery, `no_display`, `capture_denied`,
`permissions request/status`, LaunchAgent unit install, `return_observation`, replay
`--frames` modes, SIGKILL mid-recording unclean recovery, session_stop isolation, AX
state fingerprint landing for `press`/`focus`, stream idle-stop rule, macOS HUD helper
footprint returning to idle over repeated overlay cycles, `active_window`/`focused_window`
reporting and mismatch/no-focused degraded markers, app-targeted observe and
activate_app/open_app/wait actions, per-step and total `elapsed_ms`, settle-delayed
`return_observation`, warm-capture cache invalidation after actions, `[observe]` config
defaults, persisted `events.jsonl` (+ `events --from-log`), no-image observe
under `capture_denied`, lazy BGRA frame crop/downscale/hash/encode equivalence,
streamed-PNG compression parity, PNG decoding + portal `file://` URI parsing, HUD
command JSON roundtrip / disabled-HUD helper-free startup, multi-display monitor selection
for observe/ROI/overlay, strided BGRA JPEG parity with the RGBA encoder (padded and
unpadded strides), warm/cold `doctor.measured` timings, doctor permission hints +
measured CPU/RSS, and container runtime harnesses: Linux X11/AT-SPI/XTest +
`session_stop`/`session_resume` + recording/replay (`run.sh`) and the Wayland portal
client (`run_wayland.sh`).

## Measured (macOS 27, M2, real backend, HUD on, permissions granted)

Live-verified end to end: both permissions granted under the launchd identity;
`desktop_observe` returns a 2940×1912 PNG (~1.6–2.4 MB) plus 90–113 AX elements of the
focused window (with `focused` reported, including controls outside the walked tree);
ROI crops, `format: "jpeg"` (350 KB), recording/replay, overlay shapes, `stop --final`
(stays quiet), auto-start on the next tool call, and launchd restart after `kill -9` all
work. Input was verified in throwaway self-test windows: `desktop_act` `type` typed
`hello skydrive` into the focused AXTextField (field read back by the app and by the
next `observe` as `focused.value`), reporting `landed: true`; `press` (AXPress) on a
button incremented the app's counter and `landed: true` came from the AX state
fingerprint (the counter label changed from `count: 0` to `count: 1`); `focus` moved
the focused element; clicking into an already-focused empty field correctly reported
`landed: false` (no pixel change).

`skydrive doctor --json` → `measured`:

| Metric | Value |
|---|---|
| capture — cold (2940×1912, `SCScreenshotManager`) | 110–330 ms (first observe after idle) |
| capture — warm (streaming `SCStream` frame, lazy BGRA) | 0–5 ms (`doctor.measured.capture_warm_ms`) |
| capture — warm with `capture.streaming = false` | 54–62 ms |
| PNG encode + base64 (full frame, streamed from BGRA) | 18–36 ms |
| observe round-trip — cold | 160–360 ms (`doctor.measured.observe_ms`) |
| observe round-trip — warm (full PNG) | **17–30 ms** (`doctor.measured.observe_warm_ms`; spec target ≤30 ms) |
| observe round-trip — warm ROI (200×100) | ~40 ms CLI round-trip (only ROI rows converted) |
| observe `include_image: false` (no capture) | 60–100 ms CLI round-trip, no frame buffers |
| verifier poll (`doctor.measured.verify_ms`: warm capture + 320×200 ROI hash) | ~0.1 ms (click → landed ≈ input dispatch + first changed frame/hash, bounded by the 300 ms verify window) |
| idle CPU after stream stops | 0.0–0.1 % (0.0 % with `hud = false`) |
| active stream CPU (measured while capturing) | 0.2–0.3 % |
| RSS — daemon, HUD enabled (default) | physical-footprint baseline ~7–10 MB idle; warm PNG steady **~42–46 MB**; `doctor` peak **~48–53 MB** (meets the §19 60 MB budget); idle after stream stop ~24 MB |
| RSS — daemon, JPEG observe | steady ~45 MB; peak ~49 MB (`--format jpeg` encodes straight from the strided BGRA pixel buffer — no packed copy; under the 60 MB budget too) |
| footprint — HUD helper process (separate) | ~10–11 MB physical footprint steady idle, ~17 MB peak while an overlay is drawn, back to ~11 MB after it clears; combined daemon+helper ~17–19 MB idle (`vmmap --summary`; `ps` RSS over-reports shared pages) |
| binary size (release, stripped) | ~3.1 MB |

## Remaining work

**macOS: complete.** All macOS implementation, polish and local verification are done —
daemon peak ≤53 MB, warm observe 17–30 ms, idle CPU ~0 %, HUD helper ~10–11 MB idle
footprint (returns to idle after every overlay cycle; regression-tested). The only open
items require a non-macOS host or an external decision:

1. **Real Wayland session end-to-end run** — the portal client is runtime-verified against
   a mock `org.freedesktop.portal.Screenshot` service in CI/Docker
   (`scripts/linux-runtime-test/run_wayland.sh`); a real Wayland compositor +
   `xdg-desktop-portal` host is needed for the interactive portal dialog (a ScreenCast +
   PipeWire stream would be the follow-up for non-interactive captures).
2. **CI activation** — `.github/workflows/ci.yml` runs formatting, unit + fake-backend
   integration tests in debug and release, a release-binary CLI smoke test, the X11
   runtime harness (AT-SPI/XTest/recording/replay) and the Wayland portal harness on
   Linux, plus the test suite on macOS.

## Known limitations (v0.1.0)

* Linux AT-SPI works over D-Bus (`org.a11y.Bus` → AT-SPI2 registry → focused window
  tree with `Name` property names, labels/values, `press`=`Action.DoAction`,
  `focus`=`Component.GrabFocus`). It is runtime-verified in the container harness
  `scripts/linux-runtime-test/` (Xvfb + XTest + AT-SPI2 + GTK3 fixture, run via
  `docker run --rm -v "$PWD":/src -v /tmp/skydrive-linux-target:/build -w /src
  skydrive-linux-test:local dbus-run-session -- bash /src/scripts/linux-runtime-test/run.sh`),
  including AT-SPI press updating a label and XTest typing into a focused entry; it has
  not been tried on a physical Linux desktop yet.
* Linux `activate_app` / `open_app` send EWMH `_NET_ACTIVE_WINDOW` and match windows by
  `WM_CLASS` / `_NET_WM_PID`; they compile-check for Linux and are covered by the fake
  backend's tests, but have not been exercised on a physical X11 desktop yet. Wayland
  input remains `input_unavailable`.
* macOS frontmost resolution prefers `CGWindowListCopyWindowInfo` stacking order and
  cross-checks `AXFocusedApplication` / `NSWorkspace`; when they disagree the reply carries
  `active_window.mismatch` and `degraded: ["semantics:frontmost-mismatch"]` (use
  `activate_app`/`open_app` or `observe(app:...)` to target the intended app).
* Wayland capture uses the single-shot `org.freedesktop.portal.Screenshot` portal (PNG
  file URI) rather than a ScreenCast + PipeWire stream; each capture may show the portal
  permission dialog, and `act` returns typed `input_unavailable` without X11. The portal
  client is runtime-verified against a mock portal service in the container (`run_wayland.sh`);
  a real Wayland/xdg-desktop-portal session has not been exercised on this host.
* Daemon RSS peaks at ~48–53 MB with the HUD enabled (meets 60 MB for both PNG and JPEG);
  the separate AppKit HUD helper holds a ~10–11 MB physical footprint idle and returns
  to it after each overlay clears (~17 MB while an overlay is visible).
  Text-only observes (`include_image: false`) never capture. Warm observe latency
  (17–29 ms) meets the ≤30 ms target; cold observe is 160–190 ms.
* Streaming only produces new frames when the display content changes; an unchanged
  screen returns the most recent frame (correct, but timestamps aren't tracked).
* `focused` prefers an element's own `AXFocused` flag and otherwise appends the system
  `AXFocusedUIElement` as an extra element when it falls outside the bounded walk; it is
  `null` only when the app exposes no focused UI element at all.
* Live macOS capture/AX semantics require Screen Recording + Accessibility granted to the
  signed `skydrive` binary via System Settings (`skydrive permissions request`). Missing
  grants keep the daemon degraded (never exits).
* The macOS HUD is a menu-bar status item created on the process main thread (verified
  live: `hud_visible: true`); if creation fails the daemon reports `hud:<reason>` in
  `degraded` and keeps running.
