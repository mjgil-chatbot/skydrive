---
name: skydrive
description: See and drive the desktop (macOS or Linux X11) through the skydrive MCP server — screenshots, accessibility elements, mouse, keyboard, recording and replay. Use for any GUI task that needs real screen observation or input.
---

# SkyDrive — desktop eyes & hands

`skydrive` is a persistent single-writer daemon plus a thin stdio MCP bridge. It reads
the screen (`desktop_observe`) and injects mouse/keyboard input (`desktop_act`). It has
no LLM, no speech, no network. Full contract: [`SPEC.md`](../../SPEC.md).

## Tools (8)

| Tool | Purpose |
|---|---|
| `desktop_observe` | Fresh screenshot (image block) + accessibility element table + `focused` element + **`active_window`** (app/name/pid/title/bounds/source) + `focused_window`. `app` targets a specific application (`window_title`/`window_id` select one window); `ocr: true` adds native Vision OCR lines. Never acts. |
| `desktop_act` | One action or an ordered batch (`update`, ≤ 12 steps) — mouse, keyboard, `focus`/`press` on refs, **`activate_app` / `open_app` / `wait`**. Reports `landed`, `observed_change`, per-step `elapsed_ms`, total `elapsed_ms`, `active_window`. `app` activates that app first (`window_title`/`window_id` select one window). |
| `session_status` | Phase, capabilities, `degraded` reasons, displays, `held_inputs`, recording state. |
| `session_stop` | Releases held keys/buttons and cancels the in-flight batch. **Never stops the daemon.** |
| `session_resume` | Liveness probe → `{can_accept_actions}`. |
| `overlay_annotate` | Draws click-through circle/box/arrow hints on the primary display (`auto_clear_ms`, `hover_to_clear`, `[]` clears); never in captures. |
| `record_start` / `record_stop` | Local recording of observations/actions (frames + `events.jsonl`). |

The daemon is **ready to use** and never auto-stops: there is exactly one stop path,
`skydrive daemon stop --final`, run by the human. Never assume the daemon is dead —
call `session_status` first; if the socket is stale the next tool call auto-starts it.

## Coordinate model (summary of SPEC §5)

* **Screenshot pixels** — origin top-left of the monitor image returned by
  `desktop_observe`; `image.width/height/scale/origin_x/origin_y` describe it.
* **Normalized** — `{"x": 0.5, "y": 0.5, "space": "norm"}`; `0,0` is top-left, `1,1` bottom-right.
* **Element ref** — `{"ref": "e12"}` from the **most recent** `desktop_observe` on the same
  monitor. The daemon re-reads the element before dispatch and refuses with
  `element_changed` if its bounds/role moved (just observe again).
* **ROI** — `{x, y, width, height}` in screenshot pixels, must lie inside the image; the
  reply's `image.roi_origin` maps it back.

## Standard loop

1. `desktop_observe` (start with `include_image: true`, `include_semantics: true`;
   use `max_size: [1280, 800]` and `format: "jpeg"` to keep frames ~100 KB instead of a
   multi-MB PNG; `roi` for a small region; `include_image: false` for text-only models).
2. **Check `active_window.app` / `active_window.pid`** against the app you intend to
   drive. `focused_window` is the window the AX walk actually used; if it differs or
   `active_window.mismatch` is set, the reply's `degraded` carries
   `semantics:frontmost-mismatch` / `semantics:focus-mismatch` / `semantics:no-focused-element`.
3. Pick an element `ref` (preferred — `press` when the role supports it) or a normalized point.
4. `desktop_act` with one `action`, or `update: [...]` for a short sequence.
5. Check `results[i].landed` / `observed_change`; if `false`, observe again and re-target
   instead of repeating blindly. For a post-action frame use `return_observation: true`
   (it waits `settle_ms`, default 120 ms, before capturing, so you get the repainted UI).
6. `session_status` if anything looks off — read `degraded` (e.g.
   `capture:screen-recording-not-granted`, `semantics:accessibility-not-granted`) rather
   than assuming death.

## Driving the right application

* **Never assume the ambient frontmost app is the one you want.** If
  `active_window.app` is not the target:
  * `desktop_act {"activate_app": {"bundle_id": "com.brave.Browser"}}` (or `"path":
    "/Applications/Terminal.app"`, `"name"`, `"app"`, `"pid"`) — brings a running app forward
    and returns the new `active_window` (or a typed `timeout` if it did not become frontmost).
    **Prefer `bundle_id`** — two apps can share a name (e.g. a custom `Terminal` next to
    `/System/Applications/Utilities/Terminal.app`); `active_window` reports `app` (bundle id),
    `name` and `path` (the `.app` on disk) so you can pick the right one.
  * `desktop_act {"open_app": {"bundle_id": "com.mjgil.terminal"}}` (or `"path":
    "/Applications/Terminal.app"`, `"name"`) — launches it if needed, waits up to 5 s for its
    window, activates it, returns `active_window`. `open_app` launches **by bundle id**: a
    `path` (NSBundle/Info.plist) or `name` (LaunchServices) is resolved to a bundle id and
    opened with `open -b`; only if none resolves does it fall back to `open <path>`/`open -a`.
  * `desktop_observe {"app": "com.brave.Browser"}` (CLI: `skydrive observe --json --app
    com.brave.Browser`; a path-shaped value like `/Applications/Terminal.app` is matched as a
    path) — walks that app's focused/main window even without ambient focus;
    if no window matches it returns `bad_request` (it never silently shows another app).
  * `desktop_act {"app": "com.brave.Browser", "update": [...]}` — activates the app before
    step 0 (a path-shaped `app` value is treated as `path`).
* **Do not grep skydrive source to debug focus.** Read `active_window`,
  `focused_window`, and `degraded` in the reply; use `activate_app`/`open_app`/`app`.
* `activate_app`/`open_app` land when the resulting `active_window` matches the selector;
  `desktop_act` also publishes `results[i].elapsed_ms` and total `elapsed_ms`.

- **Preview risky steps with `dry_run: true`.** `desktop_act {"dry_run": true, "update": [...]}`
  resolves and validates every step (refs, `element_changed`, coordinates, chords, window guard)
  and returns each step's `plan` and `timings_ms` without activating apps, injecting input or
  verifying (`dry_run: true`, `landed: null`). Check the plan, then resend the same steps without
  `dry_run`. Every step result also carries `timings_ms` (`resolve_ms`, `dispatch_ms`, `verify_ms`),
  and `desktop_observe` returns `timings_ms` for capture/semantics/encode/ocr.

- **Send images only when needed.** `desktop_observe {"image": "changed"}` compares the frame with
  the previous observation of the same view (tolerant luma diff: a blinking text cursor is ignored,
  new text or real screen changes resend) and omits `image_b64` (`image_unchanged: true`,
  `bytes: 0`) when unchanged — use it in observe→act loops so the model reuses the frame it already
  has. With `app` + `window_title`, `crop_to_window: true` crops the image to that window
  (offset in `image.roi_origin`). For text-only steps use `include_image: false` (no capture) or
  `ocr: true`.

### Multi-window apps: select the window, never assume (critical)

One app can have several windows (e.g. a normal Brave window and a
`Brave (Private)` window, same pid). `app` alone is ambiguous: activating the
app can bring a different window of that app to the front, and pointer/keyboard
input goes to whichever window is on top at those coordinates. A pid match or
`activate_app landed:true` does **not** prove the intended window got input.

1. **List and select explicitly.** `desktop_observe {"app": "...", "window_title": "..."}`
   (CLI: `--window-title`) or `"window_id"` (CLI: `--window-id`, from a previous
   reply) selects one window. The reply's `windows` array lists every normal
   window of the app (`window_id`, `title`, `bounds`); `focused_window` is the
   selected one and carries its `window_id`. Zero or multiple matches are
   `bad_request` with the candidate list.
2. **Check the reply before acting.** Confirm `focused_window.window_id` /
   `title` is what you meant, and read `degraded`:
   * `semantics:multiple-windows` — the app has several windows and you did not
     select one. Do not type yet; re-observe with `window_title`/`window_id`.
   * `semantics:selected-window-not-frontmost` — the selected window is not the
     frontmost window; input would go elsewhere until you activate it.
3. **Activate the selected window.** `desktop_act {"app": "...", "window_title": "...", "update":[...]}`
   (or `activate_app` / `open_app` with the same window fields) raises that
   exact window (`AXRaise`) and verifies it is frontmost by `window_id`,
   returning `active_window` with that `window_id`; if it cannot, the step
   fails with `window_mismatch` listing candidates.
4. **The guard refuses wrong-window input.** After an app/window-targeted
   observe or act the daemon remembers the selected window. Pointer steps are
   checked against the topmost window at the target point, keyboard/`type`
   against the frontmost window; a different window (even the same pid) fails
   the step with `window_mismatch` instead of landing in the wrong window.
   Recover by re-observing/activating with the window selector. An observe
   without `app` clears the guard.
5. **Verify with native OCR before typing anything that matters.**
   `desktop_observe {"ocr": true}` runs on-device macOS Vision OCR on the same
   captured frame (~60-100 ms with `"ocr_level": "fast"`, ~250-350 ms with the
   default `"accurate"`) and returns `ocr.lines` (`text`, `confidence`, `bbox`
   normalized to the observation image). Confirm the expected title/page/field
   text is visible before sending text or shortcuts. Do not call the external
   `rust-wasm-onnx-ocr` skill; never type just because an activation returned
   ok.
6. **If `activate_app` popped a different window**, re-observe to learn which
   `window_id` is really frontmost; if it is not the intended window, stop and
   select by `window_title` / `window_id` instead of continuing to type.

Window selection and the input guard are implemented on macOS (CGWindowID /
AX windows) and the fake test backend; on X11 an `app`/window selector is
checked against the active window only.

### Capturing tabs / switching windows (worked pattern)

```
desktop_observe {}                                   # confirm active_window.app
desktop_act {"open_app": {"bundle_id": "com.brave.Browser"}}   # if not already frontmost
desktop_act {"update": [
  {"key": {"chord": ["cmd", "1"]}},
  {"wait": {"ms": 150}}
], "return_observation": true, "settle_ms": 200}     # observation is the post-switch frame
# repeat for cmd+2 / cmd+3; save/crop the observation image if you need files
```
`return_observation` used to return the pre-repaint frame on tab switches; the settle wait
(default 120 ms of the normal path, 200 ms here) fixes that — if a frame still looks stale,
`desktop_observe` again.

## Notes

* Recommended observe payload: `max_size: [1280, 800]`, `format: "jpeg"` (~90–150 KB vs a
  ~1.6 MB full-retina PNG). `[observe] max_size`/`format` in config can set defaults.
* Wayland without X11: capture may work, input returns `input_unavailable`.
* Permissions: grant **Screen Recording** and **Accessibility** to the `skydrive` binary
  itself (the daemon). If missing, the daemon stays up and reports `degraded`.
* `desktop_act` bounds: a batch is capped at 25 s by the daemon; a failed step does not
  stop the batch unless `stop_on_error: true`. `wait` is clamped to 2 s.
* Recording is opt-in and local-only (`~/.local/share/skydrive/recordings/`). Typed text is
  stored as `{text_len}` unless `record.include_text = true`. Inspect with
  `skydrive replay <id> --json` (never re-executes input).
* **Post-mortem:** every observe/act fact is appended to
  `~/.local/share/skydrive/events.jsonl` by default (`[runtime] events_log = true`) with
  `active_window`/`focused_window`, `action`, `elapsed_ms`, `landed`. Read it with
  `skydrive events --from-log --tail 100` — do not re-run a stopped task just to inspect it.
