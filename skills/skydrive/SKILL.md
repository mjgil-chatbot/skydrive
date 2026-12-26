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
| `desktop_observe` | Fresh screenshot (image block) + accessibility element table + focused element. Never acts. |
| `desktop_act` | One action or an ordered batch (`update`, ≤ 12 steps) — mouse, keyboard, `focus`/`press` on refs. Reports `landed`. |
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

1. `desktop_observe` (start with `include_image: true`, `include_semantics: true`; use
   `roi` or `max_size` to keep images small, `include_image: false` for text-only models).
2. Pick an element `ref` (preferred — `press` when the role supports it) or a normalized point.
3. `desktop_act` with one `action`, or `update: [...]` for a short sequence.
4. Check `results[i].landed` / `observed_change`; if `false`, observe again and re-target
   instead of repeating blindly.
5. `session_status` if anything looks off — read `degraded` (e.g.
   `capture:screen-recording-not-granted`, `semantics:accessibility-not-granted`) rather
   than assuming death.

## Notes

* Wayland without X11: capture may work, input returns `input_unavailable`.
* Permissions: grant **Screen Recording** and **Accessibility** to the `skydrive` binary
  itself (the daemon). If missing, the daemon stays up and reports `degraded`.
* `desktop_act` bounds: a batch is capped at 25 s by the daemon; a failed step does not
  stop the batch unless `stop_on_error: true`.
* Recording is opt-in and local-only (`~/.local/share/skydrive/recordings/`). Typed text is
  stored as `{text_len}` unless `record.include_text = true`. Inspect with
  `skydrive replay <id> --json` (never re-executes input).
