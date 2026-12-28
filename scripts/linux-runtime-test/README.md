# Linux runtime tests

Deterministic container harnesses for the Linux backends (no real desktop needed).

- `run.sh` — X11 runtime: starts Xvfb (1600×900, XTEST), a GTK3 fixture window
  (`fixture.py`: label, "Press Me" button, text entry), and the skydrive daemon under
  `dbus-run-session` with AT-SPI2. Asserts:
  - `observe` returns the 1600×900 image and the AT-SPI element tree with names/values;
  - AT-SPI `press` on the button lands, prints `PRESSED count=1`, and the label value
    updates to `count: 1`;
  - XTest click + `type` land (`landed: true`) and the focused element reports
    `value: "hello skydrive"`;
  - `session_stop` / `session_resume` over the daemon socket succeed (daemon stays up);
  - recording: `record start` → `observe` (PNG) + `observe --format jpeg --roi` → `type`
    → `record stop` writes `meta.json` (version/monitors/capabilities/skydrive_version),
    `events.jsonl` (record_start/record_stop, typed text redacted to `text_len`) and
    `frames/*.png` + `frames/*.jpg`; `replay <dir> --json` returns the events and a
    frames map that points at existing files;
  - `daemon stop --final` shuts down cleanly.
- `run_wayland.sh` — Wayland portal client: no compositor, `WAYLAND_DISPLAY` set and
  `DISPLAY` unset; runs `mock_portal.py` (a minimal `org.freedesktop.portal.Screenshot`
  service that answers `Screenshot()` with a Request handle and a `Response` carrying a
  `file://` PNG URI, or `response=1` when `MOCK_PORTAL_RESPONSE=1`). Asserts:
  - `self-check` reports backend `linux-wayland`, `capture: true`, `input: false`,
    `wayland: true`;
  - `observe` decodes the 64×48 portal PNG and reports it;
  - `act` returns typed `input_unavailable`;
  - a cancelled portal request returns typed `capture_denied`.

Local usage (images are built from `Dockerfile` / `Dockerfile.wayland`):

```sh
docker build -t skydrive-linux-test:local -f scripts/linux-runtime-test/Dockerfile scripts/linux-runtime-test
docker run --rm -v "$PWD":/src -v /tmp/skydrive-linux-target:/build -w /src \
  -e SKYDRIVE_BIN=/build/release/skydrive skydrive-linux-test:local \
  dbus-run-session -- bash /src/scripts/linux-runtime-test/run.sh

docker build -t skydrive-wayland-test:local -f scripts/linux-runtime-test/Dockerfile.wayland scripts/linux-runtime-test
docker run --rm -v "$PWD":/src -v /tmp/skydrive-linux-target:/build -w /src \
  -e SKYDRIVE_BIN=/build/release/skydrive skydrive-wayland-test:local \
  dbus-run-session -- bash /src/scripts/linux-runtime-test/run_wayland.sh
```

CI (`.github/workflows/ci.yml`) runs the same scripts after `cargo build --release --locked`.
A real Wayland compositor + xdg-desktop-portal session is still needed for the live
portal dialog flow; xdg-desktop-portal 1.16 + xdg-desktop-portal-wlr in the headless test
image did not export the Screenshot portal, hence the mock service.
