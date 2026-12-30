# SkyDrive — minimal desktop eyes & hands for rust-chatbot

**License:** 0BSD (zero-clause BSD). **Audience:** personal use, single user.
**Status:** specification only. No implementation yet.

## 0. One-paragraph summary

`skydrive` is a tiny, always-on, single-binary desktop driver: it **reads the screen** and
**operates the mouse and keyboard**, for macOS and Linux (X11; Wayland capture-only).
It has **no speech, no microphone, no TTS, no LLM of its own, no UI app, no cloud, no
provider keys**. It exposes its capabilities as a small MCP server so that
`rust-chatbot` (and any other coding agent) can see and drive the desktop as a
first-class tool. It is started once and runs until explicitly stopped for good
(`skydrive daemon stop --final`); it is **never** auto-stopped by a collision, a lost
confirmation, a timeout, or a failed step — and it stays alive across rust-chatbot
turns, app restarts, and desktop session re-attach. It is the "hands" layer; the model
and the conversation live in rust-chatbot.

## 1. Goals

| # | Goal |
|---|------|
| G1 | Screen observation: clean, HUD-free screenshots of the current display, a chosen monitor, or a region. |
| G2 | Screen semantics: accessibility tree / element enumeration, and focused-window text, without a vision model. |
| G3 | Input: pointer move, click, double-click, right/middle click, drag, scroll, key press, chord press, hold/release, type text. |
| G4 | Trustworthy coordinate space: screenshot pixels, normalized 0–1, and element refs; all three accepted, all resolved by one single-writer daemon. |
| G5 | Persistent daemon: one process per login session, owned by the user, never auto-exiting; survives client disconnects and agent restarts. |
| G6 | rust-chatbot first-class: a `mcpServers.skydrive` entry, stable tool names, `--json` CLI, MCP `initialize`/capability negotiation, and one `rust-chatbot` skill. |
| G7 | 0BSD: MIT-0-equivalent, no attribution requirement, no CLAs, no dependency with a copyleft or attribution requirement. |
| G8 | Minimal: no model, no UI beyond a status HUD, no telemetry, no config server, no plugin system. |

## 2. Non-goals (explicitly out of scope)

- Speech recognition, text-to-speech, wake words, audio capture or playback. (No microphone or audio permission is ever requested.)
- Any LLM call, prompt, planner, "agent brain", tool-use loop, or token budget.
- Cost caps and provider routing.
- Annotation/tutor modes (circles, arrows, labels, Guide mode) beyond one tiny optional overlay tool.
- Undo. (Recording and replay are in scope — §8.)
- Benchmark harnesses.
- Signed skill catalogs, MCP resources, prompts, resource templates.
- Windows, Android, iOS.
- Multi-user, multi-seat, remote access, network listeners.
- Auto-update, telemetry, crash uploaders, analytics.
- Any approval workflow that can block a run for a human.

## 3. Architecture

```
rust-chatbot (MCP client, provider CLI)
        │  stdio MCP (JSON-RPC 2.0), 8 tools
        ▼
  skydrive mcp  (thin stateless stdio bridge)
        │  one JSON line request / one JSON line reply over a Unix socket
        │  $XDG_RUNTIME_DIR/skydrive/owner.sock   (0600, dir 0700)
        ▼
  skydrive daemon  (single-writer, owns capture + input + policy)
        ├─ capture:   macOS ScreenCaptureKit+CGWindowList / Linux X11 MIT-SHM & ScreenShot2 / Wayland ScreenShot2 portal
        ├─ input:     macOS CGEvent / Linux XTest (X11)
        ├─ semantics: macOS AXUIElement / Linux AT-SPI2
        ├─ coordinate resolver: pixels ↔ normalized ↔ element refs
        └─ state:     session facts (in memory) + HUD
```

**Why a daemon:** one process must own the input devices and the capture stream. A
stdio MCP client comes and goes with each rust-chatbot turn; the daemon must not.
The MCP bridge is a **client of the daemon**, never the owner of the desktop.

### 3.1 Components

| Binary | Role | Lifetime |
|--------|------|----------|
| `skydrive` | single binary, subcommand dispatch (`daemon`, `mcp`, `observe`, `act`, `status`, `doctor`, `self-check`, `events`, `record`, `replay`) | short-lived CLI invocation |
| `skydrive daemon` | the Owner. Owns socket + capture + input + policy + HUD. | forever, until `stop --final` |
| `skydrive mcp` | stdio MCP server; forwards every tool call to the Owner over the socket | child of MCP host, may be spawned many times |

`skydrive mcp` must **auto-start** the daemon if the socket is missing, then attach. It
is never an error to send a tool call when the daemon is dead — the bridge starts it,
and if that fails it returns a typed `daemon_unavailable` error including the exact
`skydrive daemon start` command to run.

### 3.2 Non-restartable stopping (the DeskDive problem)

The rule: **there is exactly one way a daemon stops, and only the user can do it.**

- `skydrive daemon stop --final` — the only stop path. Removes the socket + state. No flag, signal, or error can do this.
- `SIGTERM` is ignored by the daemon unless it arrives from the user's own `stop --final` invocation (checked by ownership file). A stray `kill` therefore does nothing. `SIGKILL` cannot be trapped; the socket is then stale and the **next `skydrive mcp` call auto-restarts the daemon** (see §15).
- **Never auto-exit** on: socket client disconnect, client crash, turn end, idle time, desktop session change, screen-off, display hot-plug, HUD failure, capture permission loss (instead: set `degraded` and stay up), a failed or unconfirmable action, a paused/locked screen, an unresponsive app.
- **No automatic pause state.** The daemon never enters a `paused`/`blocked`/`needs_review` state that a client must clear. Any action that would have been "reviewed" is simply *executed*, and its outcome is recorded in the event ring (§8).
- **No confirmation prompts** of any kind. There is no `Confirm` tool, no approval window, no `unattended`/`standard` policy switch. Personal, single-user machine; the client (rust-chatbot) is the policy layer, not the daemon.
- **HUD loss is not death.** If the HUD overlay fails to create, the daemon keeps running with `hud_visible: false` and reports the reason in `session_status`.

### 3.3 Startup idempotence

- `skydrive daemon start` is a no-op if a live daemon answers the socket.
- If a socket file exists but no process answers, the daemon unlinks the stale socket and binds.
- Singleton lock: `flock` on `$XDG_RUNTIME_DIR/skydrive/owner.lock` (macOS: `~/Library/Application Support/skydrive/owner.lock`). A second `daemon start` prints `already running pid=N` and exits 0.
- Optional login item: `skydrive daemon install` writes a LaunchAgent (macOS) / systemd user unit (Linux) with `KeepAlive`/`Restart=always`. Not required for correctness, because any tool call restarts it — but recommended so the HUD is present from login.

## 4. Platform support

| Platform | Capture | Input | Semantics | Notes |
|---|---|---|---|---|
| macOS 14+ (arm64, x86_64) | ScreenCaptureKit (window+display), CGWindowList for focused-window bounds | CGEvent mouse + keyboard, Unicode text insertion | AXUIElement: windows, roles, frames, focused element, text field values (redacted for secure fields) | Requires Screen Recording + Accessibility, granted to the `skydrive` binary itself. Daemon keeps running if one is missing → `degraded`, never exits. |
| Linux X11 | MIT-SHM + `ScreenShot2` | XTest | AT-SPI2 where available; else window-tree | Full feature set. |
| Linux Wayland | `org.freedesktop.portals.ScreenCast` + PipeWire → `ScreenShot2` | not supported | AT-SPI2 where available | Capture-only. `act` returns typed `input_unavailable`; observation still works. |
| Linux headless / no DISPLAY | none | none | none | `self-check` still works; `observe` returns typed `no_display`. |
| Windows | — | — | — | Not in scope. |

### 4.1 macOS permissions nuance

The **daemon** is the process that needs Screen Recording and Accessibility. Installation
prints the exact System Settings page (macOS 26/27: *System & App Protection Override*
for Accessibility) and the client relays it.

### 4.2 Session / display identity

- The daemon records the display id set it captured on last observation.
- On display hot-plug or change, the next `observe` re-enumerates monitors and returns the new list; no error, no restart.
- Multi-monitor: `monitor_id` is the primary selector; `display_id` is the OS string. `observe` with no `monitor_id` returns the monitor containing the pointer.

## 5. Coordinate model (single authoritative rule)

This is the only place coordinate semantics are defined; every tool refers here.

- **Screenshot pixel space**: origin top-left of the *monitor* image returned by `observe`, in that image's pixel units. Every `observe` reply records `{monitor_id, width, height, scale, origin_x, origin_y}`.
- **Normalized space**: `x, y ∈ [0,1]` relative to the same monitor image. `x=0.5, y=0.5` is the image center. Allowed anywhere a point is allowed; the daemon converts.
- **Element ref**: `ref: "e<k>"` from the most recent `observe` on the same monitor. The daemon re-reads the element before dispatch and refuses (typed `element_changed`) if its bounds changed.
- **ROI**: `{x, y, width, height}` in screenshot pixels, top-left origin; must be inside the image; the reply's image is exactly the ROI, and the reply's `origin` is the ROI's origin so clients can map back.
- **Input and verification both use this same space** — there is no separate "screen point" vs "screenshot point" unit anywhere in the API.

## 6. Tool surface (MCP)

All six core tools are stable, lowercase `snake_case`, and **unprefixed** (the MCP coordinator's
`toolPrefix` is not used) so `desktop_observe` etc. appear exactly once on the consumer's
surface. Two recording tools (§8.3) are added on top.

### 6.1 `desktop_observe`

Read the screen. Never acts.

```jsonc
// request
{
  "monitor_id": "string?" | null,    // default: monitor under pointer
  "roi": {"x":int,"y":int,"width":int,"height":int} | null,
  "include_image": true,             // false = text/semantics only (cheap for text-only models)
  "include_semantics": true,         // accessibility element table
  "max_size": [w, h] | null,         // downscaled image cap; defaults to [observe] max_size
  "format": "png" | "jpeg",          // defaults to [observe] format (png unless configured)
  "text_limit": int?,                // cap on semantics text length
  "app": "string?",                  // walk this app's window instead of ambient frontmost
  "window_title": "string?",         // with app: select one window (case-insensitive title substring)
  "window_id": u64?,                 // with app: select one window by platform window id
  "ocr": false,                      // run native on-device OCR (macOS Vision) on the captured frame
  "ocr_level": "accurate" | "fast",  // recognition level (default accurate; fast is the ~60-100 ms path)
  "image": "always" | "changed",     // changed: omit an identical image (image_unchanged: true)
  "crop_to_window": false            // with app: crop the image to the selected window (not with roi)
}
// reply (content: one image + one JSON text block)
{
  "ok": true,
  "monitor_id": "...", "image": {"width":..,"height":..,"scale":..,"origin_x":..,"origin_y":..},
  "active_window": {"app":"com.brave.Browser","name":"Brave Browser","pid":912,
                    "title":"Home / X","bounds":[x,y,w,h],"layer":0,"window_id":10,"source":"cg"},
  "focused_window": {"app":"...","name":"...","pid":912,"title":"...","bounds":[x,y,w,h],
                     "window_id":10,"source":"cg"},
  "windows": [ {"title":"...","window_id":10,"bounds":[...],"source":"cg"}, ... ],   // when app is set
  "ocr": {"elapsed_ms": 64, "level": "fast",
          "lines": [ {"text":"Search", "confidence":0.98, "bbox":[0.10,0.05,0.20,0.04]}, ... ]},  // when ocr: true
  "elements": [ {"ref":"e12","role":"AXButton","title":"Search","frame":[x,y,w,h],"enabled":true}, ... ],
  "focused": {"ref":"e4","role":"AXTextField","value":"", "secure": false},
  "frame_hash": "8f3a1c02d9b4e771",  // content hash of the captured (cropped) frame
  "image_unchanged": true,           // image:"changed" only: identical to the previous view, no image bytes
  "timings_ms": {"capture_ms": 12, "semantics_ms": 7, "encode_ms": 3},  // performed phases only
  "captured_at": "rfc3339",
  "degraded": ["capture:accessibility-not-granted"]
}
```

Rules:
- Always returns the **fresh** observation; no cached-image read without capture.
- The daemon's own HUD is always excluded from the image.
- Element table entries have `ref`, `role`, `title`, `frame` (screenshot pixels), `enabled`, and (for text fields) `value` unless `secure`.
- Only the **active window's** tree is enumerated by default (not the whole desktop).
- `active_window` is the frontmost application window `{app, name, path, pid, title, bounds, layer, source}`
  (`path` is the `.app` bundle on disk, e.g. `/Applications/Terminal.app` — macOS only).
  On macOS the resolver cross-checks `CGWindowListCopyWindowInfo` stacking order (`source:"cg"`),
  `AXFocusedApplication` (`"ax"`) and `NSWorkspace.frontmostApplication` (`"workspace"`); when they
  disagree `mismatch` lists the pids and `degraded` gains `semantics:frontmost-mismatch`.
  `focused_window` is the window the AX walk actually used; a pid difference adds
  `semantics:focus-mismatch` (only when no `app` filter is set). A successful semantics walk with no
  focused element reports `focused: null` plus `degraded: ["semantics:no-focused-element"]`.
- `app` targets a named application: semantics walk that app's focused/main window (macOS by running
  bundle id / bundle path / localized name; X11 by WM_CLASS/_NET_WM_PID) and report it in `focused_window`; if no
  window matches, the reply is an error (`bad_request`), never a silent observation of another app.
- **Windows of one app are distinct targets.** `window_id` (CGWindowID on macOS, X11 window id on
  Linux) identifies the window; `focused_window` and `active_window` carry it when known. When `app` is
  set, the reply includes `windows` — the normal-layer windows of that application, front-to-back
  (`window_id`, `title`, `bounds`, `layer`). With `app`, `window_title` (case-insensitive substring)
  and/or `window_id` select exactly one of them; zero or multiple matches are a `bad_request` listing
  the candidates. Without a window selector an app with several windows adds
  `degraded: ["semantics:multiple-windows"]`, and a selected window that is not the frontmost
  layer-0 window adds `degraded: ["semantics:selected-window-not-frontmost"]`.
- **Selected-window input guard.** An `app`-targeted (or window-selected) observe remembers its
  `focused_window` as the expected window for later input; an observe without `app` clears it.
  While set, pointer input is refused with `window_mismatch` when the topmost window at the target
  point is another window, and keyboard/text input is refused when the frontmost window is another
  window (a higher-layer transient window of the same process, e.g. a menu or popover, is allowed).
  This is what stops input from landing in a different window of the same application.
- **Native OCR.** `ocr: true` runs on-device OCR (macOS Vision `VNRecognizeTextRequest`) on the
  captured (ROI-cropped) frame, downscaled to at most 960 px on its longer side. It still captures
  when `include_image` is false and is never part of the image. `ocr.lines` entries are
  `{text, confidence, bbox}` with `bbox = [x, y, width, height]` normalized to the observation image
  (origin top-left); `ocr.elapsed_ms` is the OCR call only and `ocr.level` is the level actually used
  (`accurate` default; `fast` for lowest latency). If the accurate detector fails or does not
  answer in time, the call falls back to `fast` (and later calls in the same daemon go straight to
  `fast`). Vision runs in a helper subprocess that is killed if it does not answer (1.5 s warm,
  5 s for the first request after it starts), so a wedged system service cannot hang the daemon;
  if `fast` itself times out the reply is a `timeout` error. On non-macOS the reply is
  `input_unavailable`.
- **Change-gated image.** `image: "changed"` compares the captured frame with the last delivered
  frame of the same view (monitor, crop, size, format) using a box-averaged luma thumbnail (longer
  side ≤ 1024). A change counts only when at least `max(24, pixels/20000)` thumbnail pixels differ by
  more than 20 luma levels, so a blinking text cursor (or similar tiny redraw) is ignored while new
  text or other real screen content is reported. When unchanged the reply omits
  `image_b64`/`image_mime` (encoding is skipped, `bytes: 0`), sets `image_unchanged: true`, and
  reports the last delivered `frame_hash`; the metadata (`image`), `elements`, OCR and timings are
  still returned. The default `"always"` sends the image every time (unchanged behaviour);
  `include_image: false` skips capture entirely.
- **Window-scoped image.** `crop_to_window: true` (requires `app`; cannot be combined with `roi`)
  crops the returned frame to the selected window's bounds, clipped to the monitor, and reports the
  crop offset in `image.roi_origin`. Element frames and coordinate targets remain in monitor
  screenshot pixels as before.
- `timings_ms` reports wall-clock milliseconds for the phases that ran: `capture_ms` (backend
  capture), `semantics_ms` (accessibility walk), `encode_ms` (image encoding), and `ocr_ms` (the
  OCR call, when `ocr: true`). Omitted phases did not run.
- Payload: clients should send `max_size` (e.g. `[1280, 800]`) and `format: "jpeg"` for full-screen
  observations; `[observe]` config can set defaults (§10).

### 6.2 `desktop_act`

Submit one action, or an ordered batch of actions. Never auto-confirms.

```jsonc
// request
{
  "action": {...} | null,
  "update": [ {...}, ... ] | null,   // ordered batch, ≤ 12 steps
  "monitor_id": "string?",
  "return_observation": false,        // include a fresh observation with the reply
  "verify": true,                     // post-action landed check (§7)
  "stop_on_error": false,
  "app": "string?",                  // activate this app (bundle id / name) before the steps
  "window_title": "string?",         // with app: activate/select this window (title substring)
  "window_id": u64?,                 // with app: activate/select this window by platform window id
  "dry_run": false,                  // plan + validate each step; no activation, input or verify
  "settle_ms": int?                  // wait before return_observation capture (default 120, max 2000)
}
// action types
{ "move":   {"target": pt} }
{ "click":  {"target": pt, "button":"left|right|middle", "count":1 } }
{ "drag":   {"from": pt, "to": pt, "button":"left" } }
{ "scroll": {"target": pt, "dx": int, "dy": int } }
{ "key":    {"chord": ["ctrl","shift","t"]} }   // cmd/command/meta aliases accepted
{ "hold":   {"chord": [...], "duration_ms": int} }
{ "release": {"chord": [...]} }        // release held keys/buttons
{ "type":   {"text": "string", "delay_ms": int? } }
{ "focus":   {"ref": "e12"} }
{ "press":   {"ref": "e12"} }          // accessibility "press" (preferred over click when available)
{ "activate_app": {"bundle_id":"com.brave.Browser"} }   // or {"path":..} {"name":..} {"app":..} {"pid":..}; optional "window_title"/"window_id"
{ "open_app":     {"bundle_id":"com.mjgil.terminal"} }   // or {"path":"/Applications/Terminal.app"} {"name":..} {"app":..} {"pid":..}; optional "window_title"/"window_id"
{ "wait":         {"ms": int} }                            // sleep inside the batch (≤ 2 s)
// pt = {"x": number, "y": number, "space": "px"|"norm"} | {"ref":"e12"}
```

Reply:

```jsonc
{
  "ok": true,                   // false only if the request failed; an action that failed to land says landed:false
  "landed": true,
  "observed_change": true,
  "elapsed_ms": 214,            // whole call: steps + verify + settle + optional observation
  "dry_run": true,               // present only when dry_run is true
  "results": [
    {"step":0,"landed":true,"error":null,"elapsed_ms":189,
     "plan": {"action":"click","button":"left","count":1,"x":60.0,"y":35.0},  // dry_run only
     "timings_ms": {"resolve_ms":1,"dispatch_ms":2,"verify_ms":5}},
    ...
  ],
  "active_window": {...} | null, // as §6.1 after the actions
  "settle_ms": 120,             // present when return_observation = true
  "observation": {...} | null,  // post-settle observation (active_window, focused_window, elements, image)
  "error": null | {"code":"input_unavailable|element_changed|window_mismatch|no_display|daemon_unavailable|timeout", "message":"..."}
}
```

Rules:
- **Never blocks waiting for a human.** No confirmation, no countdown, no review state.
- Bounded call: a `update` batch of 12 steps × ≤ 2 s each ≤ 25 s, then the daemon returns partial results with remaining steps marked `{landed:false,"error":{"code":"timeout"}}`. It does **not** stop the daemon or the session.
- If Wayland: `action` returns `input_unavailable` and does not mutate.
- A failed step does **not** stop the batch unless the client asked `"stop_on_error": true`.
- `activate_app` / `open_app` land when the resulting `active_window` matches the selector (including
  `window_title` / `window_id` when given); they return the window, so the caller can verify
  `active_window.app` / `active_window.window_id` before sending app-specific keys. With a window
  selector the exact AX window is raised (`AXRaise`) and the reply fails with `window_mismatch`
  (listing candidate windows) if that window cannot be made frontmost. Without one, the reply
  reports whichever window of the app is actually frontmost.
  An application selector has `bundle_id` (preferred), `path` (the `.app` bundle on disk),
  `name`, `app` (catch-all: path, bundle id, or name), or `pid`; a window reports `app` (bundle
  id), `name`, and `path` (bundle path).
  `open_app` launches **by bundle id** on macOS: a `path` is resolved through NSBundle/Info.plist
  and a `name` through LaunchServices (`fullPathForApplication`) to a bundle id, then
  `open -b <bundle id>` — so an app that shares a name with a system app (e.g. a custom
  "Terminal") launches the one asked for. Without a resolvable bundle id it falls back to
  `open <path>` / `open -a <name>`. On X11 the selector's `path`/`app`/`name` is spawned as the
  executable. Waits for the window (≤ 5 s).
- `app` on the request activates that application (same selector matching) before step 0, so a single
  call can focus an app and send keys to it. A path-shaped value (`/Applications/Terminal.app`) is
  matched as a `path`, a dotted value as a `bundle_id`, anything else by name. The same
  classification applies to `desktop_observe {"app": ...}`. Add `window_title` / `window_id` with
  `app` to select one window of a multi-window app; they are rejected (`bad_request`) without
  `app`. Activation sets the selected-window input guard (above) to the returned window.
- **Dry run.** `dry_run: true` resolves and validates every step exactly like the live path
  (element refs and `element_changed`, coordinates, chords, the window guard) and reports each step's
  resolved `plan` (`action`, resolved coordinates, chord, char count, element ref/role, selector) with
  `timings_ms.resolve_ms`; it does not call `activate_app`, inject mouse/keyboard input, change the
  selected-window guard, invalidate the frame cache, or verify. The reply has `dry_run: true`,
  `landed: null`, `observed_change: false`, and per-step `landed: null`; validation failures are step
  errors exactly as in a live batch. Steps that cannot be validated without acting (`activate_app` /
  `open_app`) plan the selector only.
- **Timings.** Every step result carries `timings_ms` = `{resolve_ms, dispatch_ms, verify_ms}`
  (wall-clock: target/ref/guard resolution, backend input call, post-action landed check). In a dry
  run `dispatch_ms` and `verify_ms` are `0`.
- **Window guard on input.** When a guard is set, a pointer step (`click`/`drag`/`scroll`) whose
  target resolves to a different window fails with `window_mismatch` (the step error, `ok:true`,
  `landed:false`), and so does a keyboard/text step (`key`/`hold`/`release`/`type`) when the
  frontmost window is a different window. Re-select/activate the window (or observe without `app`)
  to clear it.
- `return_observation: true` waits `settle_ms` (default 120 ms) after the last step before capturing,
  so the returned observation reflects the repainted UI (avoids the pre-repaint frame observed with tab
  switches). `elapsed_ms` then includes the settle and capture.

### 6.3 `session_status`

```jsonc
// request: {}
// reply
{
  "ok": true,
  "phase": "running",          // "running" | "degraded" | "unconfigured"
  "daemon": {"pid": 123, "uptime_s": 42, "version":"0.1.0", "socket": "...", "started_at": "..."},
  "capabilities": {"capture": true, "input": true, "semantics": true, "wayland": false},
  "degraded": ["..."],
  "displays": [{"monitor_id":"...","width":..,"height":..,"scale":..,"origin_x":..,"origin_y":..,"primary":true}],
  "hud_visible": true,
  "session_revision": 17,       // increments on every daemon-side event
  "held_inputs": []
}
```

### 6.4 `session_stop`

```jsonc
{ "scope": "held_inputs" }     // default: release all held keys+buttons; stop any in-flight batch
```

This is **not** an off-switch. It releases brute input state (a stuck Ctrl, a held mouse
button, a drag in progress) and cancels the *current* `desktop_act` batch. The daemon
stays up, the socket stays bound, nothing else changes.

### 6.5 `session_resume`

Read-only: returns `{"can_accept_actions": true}` when the daemon can take a new
`desktop_act`. Never clears state (there is none). Exists only as a liveness probe; it is
idempotent and cheap.

### 6.6 `overlay_annotate`  (optional, tiny)

```jsonc
{ "shapes": [ {"circle":{"x":..,"y":..,"r":..}}, {"box":{...}}, {"arrow":{"from":..,"to":..}} ],
  "hover_to_clear": true, "auto_clear_ms": 1500 }
```

Pure visual hint, click-through, never in captures. `shapes: []` clears. Optional: the
client may ignore this tool entirely.

### 6.7 `record_start` / `record_stop`  (§8)

```jsonc
// record_start {} → { "ok": true, "id": "20261226T051500Z-7f3a", "dir": "~/.local/share/skydrive/recordings/20261226T051500Z-7f3a" }
// record_stop  {} → { "ok": true, "id": "...", "dir": "...", "bytes": 123456, "events": 88, "frames": 42, "dropped": 0 }
```

Idempotent while a recording is active (`record_start` returns the active id). A
recording never blocks an action (§8.1). Replay exists only as a CLI (§8.2) — there is no
`replay` MCP tool.

### 6.8 Tool-name contract

The six core names above are frozen. `record_start` / `record_stop` are the two
recording additions (§8.3). If a consumer needs a prefix, `mcp-coordinator`'s
`toolPrefix` handles it; `skydrive` never renames. `skydrive mcp --print-config` prints the
ready-to-paste `mcpServers.skydrive` JSON entry.

## 7. Verifier (the "did it land?" check)

Only one thing replaces the huge safety machinery of the big projects: **a bounded
post-action check that costs no model time**.

After each step, the daemon captures a screen region (the ROI around the target or the
changed element bbox) and compares pixel hashes before/after:

- **landed** = the region changed within 300 ms of the input.
- **element_changed** = for `ref` targets, the element's bounds/role changed between observe and dispatch → the step is *refused*, not executed.
- A step with `landed:false` is reported; it never triggers a pause or a stop.
- `"verify": false` disables both the capture and the hash.

## 8. Recording and replay

Recording is opt-in, local-only, and the daemon is the only writer. Replay never
touches the desktop: it reads a recording back into observations and checks, it never
injects input.

### 8.1 Recording

`[record]` in config (default off) or `skydrive record start|stop` from the CLI.

```toml
[record]
dir = "~/.local/share/skydrive/recordings"   # default; created on first record
enabled = false                              # record every observe/act automatically
frames = true                                # store PNG frames; false = JSONL only
max_bytes = 512_000_000                      # ring: oldest recording pruned past this
```

A recording is one directory `recordings/<rfc3339-start>-<id>/` containing:

- `events.jsonl` — one feature per line, same `SessionFact` schema as the event ring plus
  `observation_id` and `recording_seq`; kinds `observe|act|act_result|degraded|start|stop_final|record_start|record_stop`.
- `frames/<observation_id>.png` (or `.jpg`) — the exact image the client received, after
  HUD exclusion and `exclude_apps` blackout. **Typed text is stored as `{"type":{"text_len":12,"kind":"text"}}`
  unless `record.include_text = true`** — mirrors Freefall's "typed text is not logged".
- `meta.json` — `{version, started_at, ended_at, monitors, capabilities, skydrive_version}`.

Rules:
- Recording starts on `record start` or on the first `observe` when `record.enabled = true`; ends on `record stop` / `daemon stop --final` (the file is closed cleanly).
- A recorder never blocks an action: frames are written on a background thread with a bounded queue; a full queue drops frames and marks `dropped: N` in `meta.json` — it never pauses, never errors an `act`.
- `record` never records its own HUD; `exclude_apps` applies to frames as in live captures.
- If the disk is full or the dir is unwritable: mark `degraded: ["record:<reason>"]`, close the recording, keep running.
- `skydrive record status --json` gives `{active, dir, bytes, events, frames, dropped}`.

### 8.2 Replay

`skydrive replay <recording-dir-or-id> [--json] [--speed N] [--frames none|on-change|all] [--open]`

`replay` **never executes anything on the desktop** (no input injection, no capture).
It is a renderer/reader over the recording:

- With `--json`: emits the event stream (JSONL) with the same `SessionFact` schema, plus a
  `frames` map `observation_id → path`. This is what a client or test consumes.
- Without `--json`: prints a step table (seq, ts, kind, target, landed, error) — the same
  view `skydrive replay` prints in a terminal.
- `--open`: opens a local read-only window (or a `file://` report) that scrubs frames
  beside the event list; no network, no JS API, no outbound anything.
- `replay` replays **checks**, not inputs: `landed`/`element_changed`/`timeout` are
  re-derived from stored pixels where possible, otherwise shown as recorded.
- A replay of an in-progress recording is allowed (reads up to the last flushed line).

### 8.3 MCP surface for recording (2 tools)

These are additions to the six core tools, all read-mostly:

- `record_start` `{}` → `{ok, id, dir}`; idempotent while a recording is active.
- `record_stop` `{}` → `{ok, id, dir, bytes, events, frames}`.

Replay is **CLI-only** (no MCP tool) — an agent does not need to re-read its own
recording; a human inspecting a run does.

## 9. Event ring (no journal, just the last N)

In-memory ring of the last **512** `SessionFact`s (JSONL), exposed via
`skydrive events --jsonl --after <seq>`. Fields: `seq`, `ts`, `kind` (`observe|act|act_result|degraded|start|stop_final|record_start|record_stop`), `target`, `landed`, `error`, `detail`. The ring survives `record` being off and is independent of any recording on disk. `--after N` returns everything after `N` plus `next: seq`.

**Persisted tail (default on, `[runtime] events_log`).** Every fact is also appended to
`<data>/events.jsonl` (`~/.local/share/skydrive/events.jsonl`) — one JSON line per fact, no
images and no typed text. `observe` facts carry `detail.active_window` / `detail.focused_window`
(`app`, `name`, `pid`, `title`, `source`) and `detail.elements`; `act`/`act_result` facts carry
`detail.action`, the action fields, `detail.elapsed_ms`, `target` and `landed`. The file rotates to
`events.jsonl.1` past ~2 MB. This exists so a stopped/failed run can still be diagnosed after the
daemon's in-memory ring is gone. `skydrive events --from-log [--tail N]` prints it.

## 10. Configuration (`skydrive.toml`, optional)

`~/.config/skydrive/config.toml` (macOS: `~/Library/Application Support/skydrive/config.toml`).
**Everything has a default; a missing file is valid.**

```toml
[ui]
hud = true                 # false = never create the overlay
hud_style = "menu"         # "menu" | "off"
hud_anchor = "top-right"

[capture]
exclude_self = true        # always exclude skydrive's own HUD from captures
exclude_apps = []          # bundle ids / wm_class to black out (e.g. "com.1password.1password")

[input]
type_delay_ms = 0

[runtime]
auto_start = true          # daemon start from mcp bridge when socket absent
log = "off"                # off | stderr | file:<path>
events_log = true          # append SessionFacts to <data>/events.jsonl (§9)

[observe]                  # defaults for desktop_observe / `skydrive observe`
max_size = [1280, 800]     # optional downscale cap (default: null = full resolution)
format = "jpeg"            # png (default) | jpeg

[record]                   # §8 — recording is off unless asked
enabled = false
frames = true
include_text = false
max_bytes = 512_000_000
```

No keys, no endpoints, no provider config, no policy lists. `exclude_apps` is the only
"policy" and it is honored in captures, never blocking input.

## 11. rust-chatbot first-class integration

### 11.1 The config entry (one authoritative place)

`~/.rust-chatbot/.mcp.json`:

```json
{
  "mcpServers": {
    "skydrive": { "command": "$HOME/.local/bin/skydrive", "args": ["mcp"] }
  }
}
```

No `providers.*.mcpServers` blocks are created. `rust-chatbot`'s provider bridge merges
the top-level `mcpServers` map into every provider profile (see
`chatbot-worker/src/provider_bridge/mcp_merge.rs`), so a single top-level entry reaches
Codex, Agy, OpenRouter CLI, Claude, etc. Adding per-provider copies would duplicate the
same server and is forbidden (DRY: one entry).

`scripts/setup-mcp.py` is the installer: it already copies `mcpServers` into the
`mcp-coordinator-upstream.json` sidecars for Codex and Agy and `setdefault`s top-level
entries without overwriting an existing user entry. Add `skydrive` to `DEFAULT_SERVERS`
there (`"skydrive": "skydrive"`) so it is auto-managed like `chatbot-session-mcp` and
`chatbot-lsp-mcp`.

### 11.2 The MCP coordinator path

`~/.rust-chatbot/.mcp.json` is the source; `setup-mcp.py` fans it out. The coordinator is
what the provider CLIs actually connect to and it collects the `skydrive` tools from the
upstream entry. Guardrails:

- `skydrive` tools are **not** filtered by `enabledTools` and are **not** prefixed.
- `desktop_act` batches are bounded to 25 s by the daemon itself, well under any coordinator timeout.
- The coordinator may start the bridge lazily; `skydrive mcp` must therefore be cheap to spawn and auto-start the daemon (§3.3).

### 11.3 Skill

A repo-local skill `skydrive` (registry.json entry in `rust-chatbot/skills/registry.json`)
with `SKILL.md` listing: the eight tool names (six core + `record_start`/`record_stop`), a pointer to §5, "never assume the daemon is
dead — call `session_status`", and the standard loop: `desktop_observe` → pick an element
ref or normalized point → `desktop_act` → check `landed` → repeat.

### 11.4 rust-chatbot specifics

- `skydrive` never depends on `fff` or `chrome` MCP; it is the only desktop tool when present.
- The daemon never writes into `~/.rust-chatbot/` at all.
- The rust-chatbot MCP dialog will show the `skydrive` server and its 8 tools via the existing generic `mcp_command` inspection — no rust-chatbot code change is required.
- `skydrive mcp` stdout is **only** JSON-RPC; logs go to stderr or are off.

## 12. CLI

```
skydrive daemon start [--foreground] [--log <spec>]   # idempotent; prints pid unless --foreground
skydrive daemon stop --final                           # the only way to stop the daemon for good
skydrive daemon status [--json]
skydrive observe [--json] [--out FILE] [--max-size WxH] [--format png|jpeg] [--app APP] [--roi x,y,w,h]
skydrive act '<json>'                                  # one-shot action; bare action or {action|update|app|settle_ms}
skydrive events [--jsonl] [--after N] [--from-log] [--tail N]
skydrive record start|stop|status [--json]              # §8; recording is recorded, never blocking
skydrive replay <dir-or-id> [--json] [--speed N] [--frames none|on-change|all] [--open]
skydrive doctor [--json]                               # permissions, display, socket, capabilities
skydrive self-check                                    # strictly offline, no capture
skydrive mcp [--print-config] [--headless]
skydrive --version
```

- Every subcommand accepts `--json`; JSON is always English, locale-independent.
- Exit codes: 0 ok, 1 request/action failed, 2 usage, 3 daemon unavailable.
- `--json` is the API agents use; the human text is a courtesy.

## 13. Data boundary

| What | Where it goes |
|---|---|
| `self-check` | Nothing. Local only. |
| `observe` | Image stays on this machine; the MCP client (rust-chatbot's model) receives it over stdio. |
| `act` | Nothing leaves the machine except observations the client explicitly receives. |
| `record` | Local directory `~/.local/share/skydrive/recordings/` only; frames are the exact images the client already received. Never uploaded. |
| `replay` | Reads the local recording; no network, no desktop input. |
| daemon | No network listener, no telemetry, no crash uploader, no analytics. Loopback Unix socket only (`0600`). |
| logs | `off` by default. `stderr` or a file the user names. |

The daemon has **no API key** and no provider endpoint; "what leaves your computer" is
entirely decided by the MCP client.

## 14. Security / safety posture (deliberately minimal)

- Runs as the invoking user, binds only a socket in `$XDG_RUNTIME_DIR` (`0700`) or a `SID`-locked named pipe on macOS.
- Any process running as the user can talk to the socket. Single-user machine; the credential is the filesystem's.
- `exclude_apps` blackouts and "HUD never in captures" are honored (privacy defaults, not policy).
- **No `Confirm`, no approval, no unattended switch, no protected entry.**
- **No auto-pause, no auto-stop, no session reset.** The only stop is `daemon stop --final`, run by the user.

## 15. Error taxonomy

| code | meaning |
|---|---|
| `no_display` | no accessible display |
| `capture_denied` | Screen Recording not granted |
| `accessibility_denied` | Accessibility not granted (semantics and `press` unavailable; pixel input still works) |
| `input_unavailable` | Wayland or input device missing |
| `element_changed` | ref's frame changed between observe and dispatch |
| `window_mismatch` | input would reach a different window than the selected app/window target, or the selected window could not be made frontmost |
| `timeout` | per-step or batch bound exceeded; daemon stays up |
| `daemon_unavailable` | socket missing/dead and auto-start failed; carries the start command |
| `bad_request` | malformed JSON |

A `degraded` daemon still answers `session_status` and `desktop_observe`; `desktop_act`
works as far as remaining capabilities allow.

## 16. Persistence model

- **Daemon:** lives until `daemon stop --final` or `SIGKILL`; nothing else ends it.
- **Across rust-chatbot turn end:** daemon unaffected (client disconnect is ignored).
- **Across client crash:** daemon unaffected.
- **Across daemon `SIGKILL`:** next `skydrive mcp` tool call auto-starts it; the observation is fresh; the only state that can be lost is the in-memory event ring (§9), not any recording on disk.
- **Across logout:** login item restarts it (`Restart=always`); or the next call does.
- **No `paused` state exists in the protocol.** A client that wants to stop simply stops calling.
- **Across `daemon stop --final`:** it really stops; the next tool call starts a fresh one on demand (that is `stop --final` being explicit, not auto-stop). An active recording is closed cleanly into `meta.json` first.
- **Across a daemon `SIGKILL` mid-recording:** the recording's last flushed `events.jsonl` line is kept and `meta.json` is marked `{unclean: true}`; `replay` still reads up to the last complete line.

## 17. Tests & verification (TDD from the first commit)

- Unit: coordinate conversions (px↔norm↔ref), ROI clipping, chord parsing, error mapping, ring buffer ordering.
- Integration (macOS and Linux X11, Xvfb in CI containers): start daemon → `self-check` → `observe` returns image + semantics → `act` click `landed:true` on a fixture window → `act` `ref` on a changed element returns `element_changed` → `update` 12 steps → `events --after 0` sees all of it → `session_stop` releases held keys → daemon still alive → `daemon stop --final` removes the socket.
- Recording/replay: `record start`, then `observe` + `act`, then `record stop`; the recording directory holds `events.jsonl`, `meta.json`, and one frame per observation; `replay <dir> --json` reproduces the same event seqs with no desktop input; typed text is redacted by default (`text_len` only); `replay` of a recording containing `element_changed` shows it without re-executing; a filled frame queue drops frames (`dropped: N`) without failing the `act`; `replay` of a `{unclean:true}` recording stops at the last complete line.
- Failure injection: `kill -9` the daemon, then tool call auto-restarts; revoke capture permission, daemon stays `degraded`; no DISPLAY, `observe` returns `no_display`.
- No network in any test. No real mouse movement: tests use Xvfb + a fixture window + synthetic events.
- `cargo test --release` (house rule: never debug builds).

## 18. Repository layout

```
skydrive/
  Cargo.toml                 # single crate
  LICENSE                    # 0BSD
  SPEC.md                    # this file
  src/
    main.rs                  # arg dispatch
    daemon/{mod.rs, socket.rs, capture.rs, input.rs, semantics.rs, hud.rs, ring.rs}
    record/{mod.rs, writer.rs, reader.rs, replay.rs}   # §8
    mcp/{mod.rs, tools.rs, bridge.rs}
    api.rs                   # request/reply types (serde)
    coords.rs                # §5, the only coordinate math
  tests/                     # integration, Xvfb fixtures
  skills/skydrive/SKILL.md    # for rust-chatbot's registry entry
```

Dependencies: `rmcp` (already in rust-chatbot's lockfile), `serde`, `tokio`, per-OS
crates behind `cfg` (`objc2`-family on macOS, `x11rb` + `libxtst` on Linux, `atspi` where
available). No transitive dependency may carry an attribution-required license (0BSD-only
constraint); a `cargo deny` config in CI pins that.

## 19. Non-functional budget

- Binary: single file, ≤ 6 MiB stripped, no runtime deps, no Electron/WebView/Node/Python.
- Idle CPU: < 0.2 % on both platforms. No polling loop in the daemon; it sleeps on the socket and wakes on requests, except the HUD repaint (30 Hz cap, only while visible; `hud = false` = zero wakeups).
- Memory: < 60 MiB RSS.
- Latency targets (measured, not advertised): capture ≤ 30 ms at 1080p; click → `landed` reply ≤ 40 ms typical; `desktop_observe` round-trip ≤ 60 ms typical. `skydrive doctor --json` **publishes** its measured numbers; the spec forbids claiming unproven ones.
- No telemetry, ever.

## 20. Out of scope, listed so nobody re-adds it

Voice, TTS, microphone, wake words, live conversation, realtime streaming models,
planner/LLM, cost caps, policies (Standard/Unattended/Guide/Watch), Confirm/approval,
benchmark harness, signed skill catalog, undo, per-app notes, model
routing, MCP resources/prompts, Windows/Android, auto-update, network listeners.
(Recording and replay are **in** scope — §8 — but stay local, opt-in, and never
re-execute input.)

## 21. Name & license

- Name: `skydrive` (repo `skydrive`, binary `skydrive`, skill `skydrive`).
- **License: 0BSD.** Every source file starts with the 0BSD header; `LICENSE` contains the
  standard 0BSD text ("Permission to use, copy, modify, and/or distribute this software
  for any purpose with or without fee is hereby granted..."). No NOTICE file, no CLA, no
  DCO for a personal repo.
