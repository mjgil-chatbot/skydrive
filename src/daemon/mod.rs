// 0BSD — see LICENSE.
//! The Owner: single-writer daemon state, tool handlers, coordinate resolution,
//! verifier, event ring and recording integration.

pub mod hud;
#[cfg(target_os = "macos")]
pub mod hud_macos;
pub mod server;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde_json::{Value, json};

use crate::api::*;
use crate::config::Config;
use crate::coords::{
    MAX_STEPS, global_points_to_px, px_to_global_points, resolve_coord, validate_roi,
};
use crate::daemon::hud::Hud;
use crate::keys::{Chord, parse_chord};
use crate::paths;
use crate::platform::{Backend, DisplayInfo, Frame, default_backend};
use crate::png_util::encode_png;
use crate::record::writer::{Recorder, RecordingMeta, redacted_type_detail};
use crate::ring::Ring;

const RING_CAPACITY: usize = 512;
const BATCH_DEADLINE: Duration = Duration::from_secs(25);
const STEP_BOUND: Duration = Duration::from_secs(2);
const HOLD_MAX_MS: u64 = 2000;
const VERIFY_WINDOW: Duration = Duration::from_millis(300);
const VERIFY_POLL: Duration = Duration::from_millis(15);
/// Default wait between the last action and the `return_observation` capture.
const OBSERVE_SETTLE_MS: u64 = 120;
const SETTLE_MAX_MS: u64 = 2000;
const EVENTS_LOG_MAX_BYTES: u64 = 2_000_000;

#[derive(Debug, Clone)]
pub struct StoredElement {
    pub handle: u64,
    pub role: String,
    pub title: String,
    pub frame_pt: [f64; 4],
    pub frame_px: [f64; 4],
    pub monitor_id: String,
    pub enabled: bool,
    pub value: Option<String>,
    pub secure: bool,
}

#[derive(Debug, Clone)]
pub struct HeldChord {
    pub label: String,
    pub chord: Chord,
}

/// Shared cancellation handle so `session_stop` can cut an in-flight batch
/// without waiting for the single-writer lock.
#[derive(Default)]
pub struct Control {
    cancel: std::sync::atomic::AtomicBool,
}

impl Control {
    pub fn request_cancel(&self) {
        self.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    pub fn reset(&self) {
        self.cancel
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }
    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// Baseline of the last delivered image for one view (used by `image: "changed"`).
struct ViewState {
    hash: u64,
    luma: Vec<u8>,
    luma_w: u32,
    luma_h: u32,
}

pub struct Daemon {
    pub backend: Box<dyn Backend>,
    pub control: Arc<Control>,
    pub cfg: Config,
    pub ring: Ring,
    pub revision: u64,
    pub started_at: chrono::DateTime<chrono::Utc>,
    pub started_instant: Instant,
    pub held: Vec<HeldChord>,
    pub stored_elements: HashMap<String, StoredElement>,
    /// Last delivered frame per (monitor, crop, size, format) view key: hash and
    /// box-averaged luma signature used by the change-gated image mode.
    last_views: HashMap<String, ViewState>,
    /// Window selected by the last app/window-targeted observe or act. While
    /// set, pointer/keyboard input is refused with `window_mismatch` if the
    /// frontmost window at the target is a different window of the app.
    pub window_guard: Option<ActiveWindowOut>,
    observation_counter: u64,
    pub recorder: Recorder,
    pub hud: Hud,
    pub stop_final: bool,
    pub record_degraded: Option<String>,
    pub pid: u32,
    pub socket_path: String,
}

impl Daemon {
    pub fn new(cfg: Config) -> Self {
        let recorder = Recorder::new(cfg.record.clone());
        let mut backend = default_backend();
        backend.configure(&cfg);
        let mut ui = cfg.ui.clone();
        if backend.name() == "fake" {
            // The test backend never creates desktop windows.
            ui.hud = false;
            ui.hud_style = "off".into();
        }
        let hud = Hud::new(&ui);
        let mut daemon = Self {
            backend,
            control: Arc::new(Control::default()),
            cfg,
            ring: Ring::new(RING_CAPACITY),
            revision: 0,
            started_at: chrono::Utc::now(),
            started_instant: Instant::now(),
            held: Vec::new(),
            stored_elements: HashMap::new(),
            last_views: HashMap::new(),
            window_guard: None,
            observation_counter: 0,
            recorder,
            hud,
            stop_final: false,
            record_degraded: None,
            pid: std::process::id(),
            socket_path: paths::socket_path().display().to_string(),
        };
        daemon.emit(FactKind::Start, None, None, None, None, None);
        daemon
    }

    fn emit(
        &mut self,
        kind: FactKind,
        target: Option<String>,
        landed: Option<bool>,
        error: Option<String>,
        observation_id: Option<String>,
        detail: Option<Value>,
    ) -> SessionFact {
        self.revision += 1;
        let fact = self
            .ring
            .record(kind, target, landed, error, observation_id, detail);
        self.recorder.record_fact(&fact);
        self.persist_event(&fact);
        fact
    }

    /// Append a fact to `<data>/events.jsonl` so a stopped run can be inspected later.
    fn persist_event(&self, fact: &SessionFact) {
        if !self.cfg.runtime.events_log {
            return;
        }
        let path = paths::events_log_path();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(meta) = std::fs::metadata(&path) {
            if meta.len() > EVENTS_LOG_MAX_BYTES {
                let _ = std::fs::rename(&path, path.with_extension("jsonl.1"));
            }
        }
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            if let Ok(line) = serde_json::to_string(fact) {
                use std::io::Write as _;
                let _ = writeln!(file, "{line}");
            }
        }
    }

    fn sleep_cancelable(&self, ms: u64) {
        let mut remaining = ms;
        while remaining > 0 && !self.control.is_cancelled() {
            let slice = remaining.min(25);
            std::thread::sleep(Duration::from_millis(slice));
            remaining -= slice;
        }
    }

    fn degraded_list(&self, displays: &[DisplayInfo]) -> Vec<String> {
        let mut degraded = Vec::new();
        let caps = self.backend.capabilities();
        let perms = self.backend.permissions();
        if displays.is_empty() {
            degraded.push("capture:no-display".into());
        }
        if !perms.screen_recording {
            degraded.push("capture:screen-recording-not-granted".into());
        }
        if !perms.accessibility {
            degraded.push("semantics:accessibility-not-granted".into());
        }
        if !caps.input {
            degraded.push("input:unavailable".into());
        }
        if self.hud.state.enabled && !self.hud.state.visible {
            degraded.push(format!(
                "hud:{}",
                self.hud
                    .state
                    .reason
                    .clone()
                    .unwrap_or_else(|| "not visible".into())
            ));
        }
        if let Some(reason) = &self.record_degraded {
            degraded.push(format!("record:{reason}"));
        }
        degraded
    }

    fn all_displays(&self) -> Result<Vec<DisplayInfo>, ApiError> {
        let displays = self.backend.displays()?;
        if displays.is_empty() {
            return Err(ApiError::new(ErrorCode::NoDisplay, "no accessible display"));
        }
        Ok(displays)
    }

    fn pick_display(
        &self,
        displays: &[DisplayInfo],
        monitor_id: Option<&str>,
    ) -> Result<DisplayInfo, ApiError> {
        if let Some(wanted) = monitor_id {
            return displays
                .iter()
                .find(|d| d.monitor_id == wanted || d.display_id == wanted)
                .cloned()
                .ok_or_else(|| ApiError::bad_request(format!("unknown monitor_id: {wanted}")));
        }
        if let Some((px, py)) = self.backend.pointer_position() {
            if let Some(d) = displays.iter().find(|d| {
                px >= d.origin_x
                    && py >= d.origin_y
                    && px < d.origin_x + d.width as f64 / d.scale
                    && py < d.origin_y + d.height as f64 / d.scale
            }) {
                return Ok(d.clone());
            }
        }
        if let Some(primary) = displays.iter().find(|d| d.primary) {
            return Ok(primary.clone());
        }
        Ok(displays[0].clone())
    }

    pub fn handle(&mut self, req: Request) -> Reply {
        if let Some(reason) = self.recorder.stop_after_fatal() {
            crate::log::error(format!("recording closed: {reason}"));
            self.record_degraded = Some(reason);
            self.revision += 1;
        }
        let args = if req.args.is_null() {
            json!({})
        } else {
            req.args.clone()
        };
        match req.tool.as_str() {
            TOOL_OBSERVE => match serde_json::from_value::<ObserveArgs>(args) {
                Ok(a) => self.handle_observe(a),
                Err(e) => Reply::err(ApiError::bad_request(format!(
                    "bad desktop_observe args: {e}"
                ))),
            },
            TOOL_ACT => match serde_json::from_value::<ActArgs>(args) {
                Ok(a) => self.handle_act(a),
                Err(e) => Reply::err(ApiError::bad_request(format!("bad desktop_act args: {e}"))),
            },
            TOOL_SESSION_STATUS => Reply::ok(self.session_status()),
            TOOL_SESSION_STOP => match serde_json::from_value::<SessionStopArgs>(args) {
                Ok(a) => Reply::ok(self.session_stop(a)),
                Err(e) => Reply::err(ApiError::bad_request(format!("bad session_stop args: {e}"))),
            },
            TOOL_SESSION_RESUME => Reply::ok(json!({
                "can_accept_actions": !self.stop_final,
            })),
            TOOL_OVERLAY_ANNOTATE => match serde_json::from_value::<OverlayArgs>(args) {
                Ok(a) => self.overlay_annotate(a),
                Err(e) => Reply::err(ApiError::bad_request(format!(
                    "bad overlay_annotate args: {e}"
                ))),
            },
            TOOL_RECORD_START => self.handle_record_start(),
            TOOL_RECORD_STOP => self.handle_record_stop(),
            OP_PING => Reply::ok(json!({
                "pong": true,
                "pid": self.pid,
                "version": VERSION,
                "session_revision": self.revision,
            })),
            OP_EVENTS => {
                let after = args.get("after").and_then(Value::as_u64).unwrap_or(0);
                Reply::ok(json!({
                    "events": self.ring.after(after),
                    "next": self.ring.next_seq(),
                }))
            }
            OP_RECORD_STATUS => Reply::from_value(self.recorder.status_json()),
            OP_DOCTOR => Reply::ok(self.doctor()),
            OP_REQUEST_PERMISSIONS => Reply::ok(self.request_permissions()),
            OP_STOP_FINAL => {
                self.stop_final = true;
                Reply::ok(json!({"stopping": true}))
            }
            other => Reply::err(ApiError::bad_request(format!("unknown tool: {other}"))),
        }
    }

    // ---------------------------------------------------------------- status

    pub fn session_status(&self) -> Value {
        let displays = self.backend.displays().unwrap_or_default();
        let degraded = self.degraded_list(&displays);
        let caps = self.backend.capabilities();
        let phase = if displays.is_empty() {
            "unconfigured"
        } else if !degraded.is_empty() {
            "degraded"
        } else {
            "running"
        };
        json!({
            "phase": phase,
            "daemon": {
                "pid": self.pid,
                "uptime_s": self.started_instant.elapsed().as_secs(),
                "version": VERSION,
                "socket": self.socket_path,
                "started_at": self.started_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                "backend": self.backend.name(),
            },
            "capabilities": caps,
            "degraded": degraded,
            "displays": displays.iter().map(|d| d.out()).collect::<Vec<_>>(),
            "hud_visible": self.hud.is_visible(),
            "session_revision": self.revision,
            "held_inputs": self.held.iter().map(|h| h.label.clone()).collect::<Vec<_>>(),
            "recording": self.recorder.status_json(),
        })
    }

    fn permission_hints(&self) -> Vec<String> {
        let perms = self.backend.permissions();
        let exe = std::env::current_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "skydrive".to_string());
        let mut hints: Vec<String> = Vec::new();
        if !perms.screen_recording {
            hints.push(format!(
                "Grant Screen Recording to {exe} in System Settings > Privacy & Security > Screen & System Audio Recording (macOS 26/27: System & App Protection Override)."
            ));
        }
        if !perms.accessibility && self.backend.name() == "macos" {
            hints.push(format!(
                "Grant Accessibility to {exe} in System Settings > Privacy & Security > Accessibility."
            ));
        }
        hints
    }

    /// `__request_permissions`: pop the OS prompts so the daemon is listed in System
    /// Settings, then report the resulting state.
    fn request_permissions(&mut self) -> Value {
        let perms = self.backend.request_permissions();
        write_permission_marker();
        self.revision += 1;
        json!({
            "permissions": {
                "screen_recording": perms.screen_recording,
                "accessibility": perms.accessibility,
            },
            "prompted": true,
            "hints": self.permission_hints(),
            "note": "Approve skydrive in the system dialogs / System Settings; the daemon keeps running either way.",
        })
    }

    /// On daemon start, ask once per install for missing macOS permissions so the
    /// daemon shows up in System Settings without blocking anything.
    pub fn maybe_prompt_permissions(&mut self) -> bool {
        let perms = self.backend.permissions();
        let macos = self.backend.name() == "macos";
        if perms.screen_recording && (!macos || perms.accessibility) {
            return false;
        }
        let marker = paths::support_dir().join("permissions_prompted");
        let stamp = binary_stamp();
        if std::fs::read_to_string(&marker).ok().as_deref() == Some(stamp.as_str()) {
            return false;
        }
        self.backend.request_permissions();
        let _ = std::fs::write(&marker, stamp);
        crate::log::info("requested macOS permissions (Screen Recording + Accessibility)");
        true
    }

    fn doctor(&self) -> Value {
        let displays = self.backend.displays().unwrap_or_default();
        let perms = self.backend.permissions();
        let mut measured = serde_json::Map::new();
        if perms.screen_recording && !displays.is_empty() {
            let excludes = if self.cfg.capture.exclude_self {
                self.backend.hud_windows()
            } else {
                Vec::new()
            };
            let start = Instant::now();
            if let Ok(frame) = self.backend.capture(&displays[0], &excludes) {
                measured.insert(
                    "capture_ms".into(),
                    json!((start.elapsed().as_secs_f64() * 10000.0).round() / 10.0),
                );
                measured.insert("capture_width".into(), json!(frame.width));
                measured.insert("capture_height".into(), json!(frame.height));
                // Full observe pipeline without IPC: capture + PNG/JPEG encode + base64.
                let encode_start = Instant::now();
                let encoded = crate::image_encode::encode_frame(&frame, "png");
                if let Ok(bytes) = encoded {
                    let _b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                    measured.insert(
                        "encode_ms".into(),
                        json!((encode_start.elapsed().as_secs_f64() * 10000.0).round() / 10.0),
                    );
                    measured.insert(
                        "observe_ms".into(),
                        json!((start.elapsed().as_secs_f64() * 10000.0).round() / 10.0),
                    );
                }
                // Release the cold frame before the warm pass so the two ~22 MB frames
                // never overlap in memory.
                drop(frame);
                // Second (warm) pass: uses the streaming capture when the backend has it.
                let warm_start = Instant::now();
                if let Ok(warm) = self.backend.capture(&displays[0], &excludes) {
                    measured.insert(
                        "capture_warm_ms".into(),
                        json!((warm_start.elapsed().as_secs_f64() * 10000.0).round() / 10.0),
                    );
                    if let Ok(bytes) = crate::image_encode::encode_frame(&warm, "png") {
                        let _b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                        measured.insert(
                            "observe_warm_ms".into(),
                            json!((warm_start.elapsed().as_secs_f64() * 10000.0).round() / 10.0),
                        );
                    }
                }
                // Verifier pass (no input): what each post-action poll costs — capture a
                // warm frame and hash a 320x200 centre ROI, like `capture_hash` does.
                let width = displays[0].width;
                let height = displays[0].height;
                let roi = Roi {
                    x: (width.saturating_sub(320) / 2) as i64,
                    y: (height.saturating_sub(200) / 2) as i64,
                    width: 320.min(width),
                    height: 200.min(height),
                };
                let verify_start = Instant::now();
                if let Ok(frame) = self.backend.capture(&displays[0], &excludes) {
                    if frame.hash_roi(&roi).is_some() {
                        measured.insert(
                            "verify_ms".into(),
                            json!((verify_start.elapsed().as_secs_f64() * 10000.0).round() / 10.0),
                        );
                    }
                }
            }
        }
        let sample_ms = 500u64;
        let (cpu_percent, peak_mb) = crate::sysinfo::measure(sample_ms);
        if let Some(cpu) = cpu_percent {
            measured.insert(
                "daemon_cpu_percent".into(),
                json!((cpu * 100.0).round() / 100.0),
            );
            measured.insert("cpu_sample_ms".into(), json!(sample_ms));
        }
        if let Some(peak) = peak_mb {
            measured.insert(
                "daemon_rss_peak_mb".into(),
                json!((peak * 100.0).round() / 100.0),
            );
        }
        let hints = self.permission_hints();
        json!({
            "version": VERSION,
            "backend": self.backend.name(),
            "pid": self.pid,
            "socket": self.socket_path,
            "socket_exists": std::path::Path::new(&self.socket_path).exists(),
            "permissions": {
                "screen_recording": perms.screen_recording,
                "accessibility": perms.accessibility,
            },
            "capabilities": self.backend.capabilities(),
            "displays": displays.iter().map(|d| d.out()).collect::<Vec<_>>(),
            "degraded": self.degraded_list(&displays),
            "hud_visible": self.hud.is_visible(),
            "hud_reason": self.hud.state.reason,
            "measured": measured,
            "hints": hints,
            "config_path": paths::config_path().display().to_string(),
            "recordings_dir": self.cfg.record.recordings_dir().display().to_string(),
        })
    }

    // --------------------------------------------------------------- observe

    fn handle_observe(&mut self, args: ObserveArgs) -> Reply {
        match self.observe(&args) {
            Ok(Value::Object(map)) => Reply::ok_map(map),
            Ok(value) => Reply::ok(value),
            Err(e) => Reply::err(e),
        }
    }

    fn observe(&mut self, args: &ObserveArgs) -> Result<Value, ApiError> {
        let displays = self.all_displays()?;
        let display = self.pick_display(&displays, args.monitor_id.as_deref())?;
        let selector: Option<AppSelector> = match args.app.as_deref() {
            Some(app) => Some(
                AppSelector::from_app_string(app)
                    .with_window(args.window_title.clone(), args.window_id),
            ),
            None => {
                if args.window_title.is_some() || args.window_id.is_some() {
                    return Err(ApiError::bad_request(
                        "window_title/window_id require app",
                    ));
                }
                None
            }
        };
        let image_mode = match args.image.as_deref() {
            None | Some("always") => "always",
            Some("changed") => "changed",
            Some(other) => {
                return Err(ApiError::bad_request(format!(
                    "unsupported image mode '{other}' (expected always or changed)"
                )));
            }
        };
        if args.crop_to_window && selector.is_none() {
            return Err(ApiError::bad_request("crop_to_window requires app"));
        }
        if args.crop_to_window && args.roi.is_some() {
            return Err(ApiError::bad_request(
                "crop_to_window cannot be combined with roi",
            ));
        }
        let window_roi: Option<Roi> = if args.crop_to_window {
            let selected = self
                .backend
                .focused_window_for(selector.as_ref())
                .ok_or_else(|| {
                    ApiError::bad_request("crop_to_window: no window matches the selector")
                })?;
            let bounds = selected.bounds.ok_or_else(|| {
                ApiError::bad_request("crop_to_window: the selected window has no bounds")
            })?;
            let (x0, y0) = global_points_to_px(bounds[0], bounds[1], &display.out());
            let x1 = x0 + bounds[2] * display.scale;
            let y1 = y0 + bounds[3] * display.scale;
            let cx0 = x0.round().max(0.0);
            let cy0 = y0.round().max(0.0);
            let cx1 = x1.round().min(display.width as f64);
            let cy1 = y1.round().min(display.height as f64);
            let width = (cx1 - cx0).max(0.0);
            let height = (cy1 - cy0).max(0.0);
            if width < 8.0 || height < 8.0 {
                return Err(ApiError::bad_request(
                    "crop_to_window: the selected window has no visible area",
                ));
            }
            Some(Roi {
                x: cx0 as i64,
                y: cy0 as i64,
                width: width as u32,
                height: height as u32,
            })
        } else {
            None
        };
        let excludes = if self.cfg.capture.exclude_self {
            self.backend.hud_windows()
        } else {
            Vec::new()
        };
        // Text-only observations (include_image=false) do not need pixels at all: skip
        // the capture so they stay fast, low-memory, and work when capture is denied.
        // OCR needs pixels even when the image itself is not returned.
        let capture_started = Instant::now();
        let frame: Option<Frame> = if args.include_image || args.ocr {
            Some(self.backend.capture(&display, &excludes)?)
        } else {
            None
        };
        let capture_ms = frame
            .as_ref()
            .map(|_| capture_started.elapsed().as_millis() as u64);

        let effective_roi = window_roi.or(args.roi);
        let (source_frame, roi_origin) = match (effective_roi, frame) {
            (Some(roi), Some(frame)) => {
                let r = validate_roi(&roi, frame.width, frame.height)?;
                (Some(frame.crop(&r)?), Some([r.x, r.y]))
            }
            (None, Some(frame)) => (Some(frame), None),
            (None, None) => (None, None),
            (Some(_), None) => (None, None),
        };

        // Downscale on demand; BGRA-backed frames are sampled directly without a
        // full RGBA conversion. `max_size` falls back to `[observe] max_size`.
        let effective_max_size = args.max_size.or(self.cfg.observe.max_size);
        let downscaled: Option<(Vec<u8>, u32, u32)> = match (&source_frame, effective_max_size) {
            (Some(source), Some([mw, mh])) => Some(source.downscale(mw, mh)?),
            _ => None,
        };
        let out_dims = match (&downscaled, &source_frame) {
            (Some((_, w, h)), _) => (*w, *h),
            (None, Some(source)) => (source.width, source.height),
            (None, None) => (display.width, display.height),
        };
        // Remember the pre-downscale dimensions, then release frames as soon as the
        // image is encoded (they are shared with ScreenCaptureKit's pixel buffers).
        let source_dims = source_frame
            .as_ref()
            .map(|f| (f.width, f.height))
            .unwrap_or((display.width, display.height));
        // On-device OCR of the captured frame (macOS Vision). Runs before the
        // frame is released; bounding boxes are normalized to the image.
        let ocr_out: Option<OcrOut> = if args.ocr {
            let level = crate::ocr::OcrLevel::parse(args.ocr_level.as_deref())?;
            // Vision's cost scales with the input pixel count. OCR the captured
            // (ROI-cropped) frame at up to 960 px on its longer side; bounding
            // boxes are normalized, so they map to any observation size.
            const OCR_MAX_SIDE: u32 = 960;
            let frame_for_ocr = source_frame.as_ref().ok_or_else(|| {
                ApiError::new(ErrorCode::CaptureDenied, "capture produced no image data")
            })?;
            let (rgba, w, h) =
                if frame_for_ocr.width > OCR_MAX_SIDE || frame_for_ocr.height > OCR_MAX_SIDE {
                    frame_for_ocr.downscale(OCR_MAX_SIDE, OCR_MAX_SIDE)?
                } else {
                    (
                        frame_for_ocr.to_rgba_vec()?,
                        frame_for_ocr.width,
                        frame_for_ocr.height,
                    )
                };
            Some(crate::ocr::recognize_rgba(rgba, w, h, level)?)
        } else {
            None
        };

        let mut elements: Vec<ElementOut> = Vec::new();
        let mut focused: Option<FocusedOut> = None;
        let mut stored: HashMap<String, StoredElement> = HashMap::new();

        let semantics_started = Instant::now();
        let semantics_requested = args.include_semantics && self.backend.capabilities().semantics;
        let mut semantics_error: Option<String> = None;
        let mut focused_window: Option<ActiveWindowOut> = None;
        if semantics_requested {
            match self.backend.active_window_elements_for(selector.as_ref()) {
                Err(e) => {
                    // An explicit app filter must fail loudly rather than degrade:
                    // otherwise the reply looks like an observation of another app.
                    if args.app.is_some() {
                        return Err(e);
                    }
                    semantics_error = Some(format!("semantics:{}", e.code.as_str()));
                }
                Ok(raw_elements) => {
                    focused_window = self.backend.focused_window_for(selector.as_ref());
                    for (index, raw) in raw_elements.into_iter().enumerate() {
                        let reference = format!("e{}", index + 1);
                        let (px, py) =
                            global_points_to_px(raw.frame[0], raw.frame[1], &display.out());
                        let (sx, sy) = (raw.frame[2] * display.scale, raw.frame[3] * display.scale);
                        let frame_px = [px, py, sx, sy];
                        let mut title = raw.title.clone();
                        let mut value = raw.value.clone();
                        if let Some(limit) = args.text_limit {
                            title = truncate_chars(&title, limit as usize);
                            value = value.map(|v| truncate_chars(&v, limit as usize));
                        }
                        let shown_value = if raw.secure { None } else { value.clone() };
                        if raw.focused {
                            focused = Some(FocusedOut {
                                reference: reference.clone(),
                                role: raw.role.clone(),
                                value: shown_value.clone().unwrap_or_default(),
                                secure: raw.secure,
                            });
                        }
                        elements.push(ElementOut {
                            reference: reference.clone(),
                            role: raw.role.clone(),
                            title: title.clone(),
                            frame: frame_px,
                            enabled: raw.enabled,
                            value: shown_value,
                            secure: if raw.secure { Some(true) } else { None },
                        });
                        stored.insert(
                            reference,
                            StoredElement {
                                handle: raw.handle,
                                role: raw.role,
                                title,
                                frame_pt: raw.frame,
                                frame_px,
                                monitor_id: display.monitor_id.clone(),
                                enabled: raw.enabled,
                                value,
                                secure: raw.secure,
                            },
                        );
                    }
                }
            }
        }
        let semantics_ms = if semantics_requested {
            Some(semantics_started.elapsed().as_millis() as u64)
        } else {
            None
        };
        self.stored_elements = stored;
        let active_window = self.backend.active_window();
        // An app/window-targeted observation guards subsequent input: it may
        // only reach the window that was actually selected.
        self.window_guard = match (&selector, &focused_window) {
            (Some(_), Some(w)) => Some(w.clone()),
            _ => None,
        };

        self.observation_counter += 1;
        let observation_id = format!("obs-{:06}", self.observation_counter);
        let captured_at = now_rfc3339();

        let requested_format = args
            .format
            .clone()
            .unwrap_or_else(|| self.cfg.observe.format.clone())
            .to_ascii_lowercase();
        let (format_name, mime, frame_ext) = match requested_format.as_str() {
            "png" => ("png", "image/png", "png"),
            "jpeg" | "jpg" => ("jpeg", "image/jpeg", "jpg"),
            other => {
                return Err(ApiError::bad_request(format!(
                    "unsupported image format '{other}' (expected png or jpeg)"
                )));
            }
        };
        let frame_hash: Option<u64> = source_frame.as_ref().and_then(|source| {
            source.hash_roi(&Roi {
                x: 0,
                y: 0,
                width: source.width,
                height: source.height,
            })
        });
        // Tolerant change detection: compare a box-averaged luma thumbnail with
        // the last delivered frame, so a blinking text cursor does not resend
        // the image while real text/screen changes do.
        let current_luma: Option<(Vec<u8>, u32, u32)> =
            if args.include_image && image_mode == "changed" {
                source_frame
                    .as_ref()
                    .and_then(|source| source.luma_signature(1024))
            } else {
                None
            };
        let encode_started = Instant::now();
        let mut image_bytes: Option<Vec<u8>> = None;
        let mut image_unchanged = false;
        let mut report_hash = frame_hash;
        if args.include_image {
            let gate_key = format!(
                "{}|{:?}|{:?}|{}|{:?}",
                display.monitor_id, roi_origin, source_dims, format_name, effective_max_size
            );
            if image_mode == "changed" {
                if let (Some(_), Some((luma, lw, lh))) = (frame_hash, &current_luma) {
                    if let Some(prev) = self.last_views.get(&gate_key) {
                        if prev.luma_w == *lw
                            && prev.luma_h == *lh
                            && !crate::platform::is_significant_change(&prev.luma, luma, *lw, *lh)
                        {
                            image_unchanged = true;
                            report_hash = Some(prev.hash);
                        }
                    }
                }
            }
            if !image_unchanged {
                let source = source_frame.as_ref().ok_or_else(|| {
                    ApiError::new(ErrorCode::CaptureDenied, "capture produced no image data")
                })?;
                let bytes = if let Some((rgba, w, h)) = &downscaled {
                    if format_name == "jpeg" {
                        crate::png_util::encode_jpeg(rgba, *w, *h)?
                    } else {
                        encode_png(rgba, *w, *h)?
                    }
                } else {
                    crate::image_encode::encode_frame(source, format_name)?
                };
                if image_mode == "changed" {
                    if let (Some(hash), Some((luma, lw, lh))) = (frame_hash, current_luma.clone()) {
                        if self.last_views.len() >= 32 && !self.last_views.contains_key(&gate_key) {
                            self.last_views.clear();
                        }
                        self.last_views.insert(
                            gate_key,
                            ViewState {
                                hash,
                                luma,
                                luma_w: lw,
                                luma_h: lh,
                            },
                        );
                    }
                }
                image_bytes = Some(bytes);
            }
        }
        let encode_ms = if args.include_image {
            Some(encode_started.elapsed().as_millis() as u64)
        } else {
            None
        };
        drop(downscaled);
        drop(source_frame);

        // Auto-start a recording on the first observe when record.enabled = true.
        if self.cfg.record.enabled && !self.recorder.is_active() {
            let _ = self.ensure_recording();
        }

        self.emit(
            FactKind::Observe,
            Some(display.monitor_id.clone()),
            None,
            None,
            Some(observation_id.clone()),
            Some(json!({
                "width": out_dims.0,
                "height": out_dims.1,
                "roi_origin": roi_origin,
                "elements": elements.len(),
                "active_window": active_window_detail(active_window.as_ref()),
                "focused_window": active_window_detail(focused_window.as_ref()),
            })),
        );

        if let Some(bytes) = &image_bytes {
            self.recorder
                .record_frame(&observation_id, bytes, frame_ext);
        }

        let image = ImageMeta {
            width: out_dims.0,
            height: out_dims.1,
            scale: display.scale,
            origin_x: display.origin_x,
            origin_y: display.origin_y,
            roi_origin,
            source_width: if out_dims.0 != source_dims.0 {
                Some(source_dims.0)
            } else {
                None
            },
            source_height: if out_dims.1 != source_dims.1 {
                Some(source_dims.1)
            } else {
                None
            },
        };

        let mut out = serde_json::Map::new();
        out.insert("monitor_id".into(), json!(display.monitor_id));
        out.insert("image".into(), serde_json::to_value(&image).unwrap());
        out.insert("elements".into(), serde_json::to_value(&elements).unwrap());
        out.insert(
            "focused".into(),
            match &focused {
                Some(f) => serde_json::to_value(f).unwrap(),
                None => Value::Null,
            },
        );
        out.insert(
            "active_window".into(),
            match &active_window {
                Some(w) => serde_json::to_value(w).unwrap(),
                None => Value::Null,
            },
        );
        out.insert(
            "focused_window".into(),
            match &focused_window {
                Some(w) => serde_json::to_value(w).unwrap(),
                None => Value::Null,
            },
        );
        if let Some(sel) = &selector {
            out.insert(
                "windows".into(),
                serde_json::to_value(self.backend.app_windows(sel)).unwrap(),
            );
        }
        if let Some(ocr) = &ocr_out {
            out.insert("ocr".into(), serde_json::to_value(ocr).unwrap());
        }
        if let Some(hash) = report_hash {
            out.insert("frame_hash".into(), json!(format!("{hash:016x}")));
        }
        if args.include_image && image_mode == "changed" {
            out.insert("image_unchanged".into(), json!(image_unchanged));
        }
        out.insert(
            "timings_ms".into(),
            serde_json::to_value(ObserveTimings {
                capture_ms,
                semantics_ms,
                encode_ms,
                ocr_ms: ocr_out.as_ref().map(|o| o.elapsed_ms),
            })
            .unwrap(),
        );
        out.insert("captured_at".into(), json!(captured_at));
        let mut degraded = self.degraded_list(&displays);
        if let Some(err) = &semantics_error {
            degraded.push(err.clone());
        }
        if semantics_requested && semantics_error.is_none() {
            if let Some(aw) = &active_window {
                if aw.mismatch.is_some() {
                    degraded.push("semantics:frontmost-mismatch".into());
                }
            }
            if let Some(sel) = &selector {
                let candidates = self.backend.app_windows(sel);
                if candidates.len() > 1 && !sel.selects_window() {
                    degraded.push("semantics:multiple-windows".into());
                }
                if let (Some(aw), Some(fw)) = (&active_window, &focused_window) {
                    let same_pid = aw.pid == fw.pid;
                    let different_window = match (aw.window_id, fw.window_id) {
                        (Some(a), Some(b)) => a != b,
                        _ => aw.title != fw.title,
                    };
                    if same_pid && different_window && aw.layer.unwrap_or(0) == 0 {
                        degraded.push("semantics:selected-window-not-frontmost".into());
                    }
                }
            } else if let (Some(aw), Some(fw)) = (&active_window, &focused_window) {
                if aw.pid != fw.pid {
                    degraded.push("semantics:focus-mismatch".into());
                }
            }
            if focused.is_none() {
                degraded.push("semantics:no-focused-element".into());
            }
        }
        out.insert("degraded".into(), json!(degraded));
        out.insert("observation_id".into(), json!(observation_id));
        out.insert("format".into(), json!(format_name));
        out.insert(
            "bytes".into(),
            json!(image_bytes.as_ref().map(|b| b.len()).unwrap_or(0)),
        );
        if let Some(bytes) = image_bytes {
            out.insert(
                "image_b64".into(),
                json!(base64::engine::general_purpose::STANDARD.encode(bytes)),
            );
            out.insert("image_mime".into(), json!(mime));
        } else {
            out.insert("image_mime".into(), Value::Null);
        }
        // Emit as a Value (the flatten in Reply::ok handles the object).
        Ok(Value::Object(out))
    }

    // ------------------------------------------------------------------- act

    fn handle_act(&mut self, args: ActArgs) -> Reply {
        match self.act(&args) {
            Ok(value) => Reply::ok(value),
            Err(e) => Reply::err(e),
        }
    }

    fn act(&mut self, args: &ActArgs) -> Result<Value, ApiError> {
        let steps: Vec<Action> = match (&args.action, &args.update) {
            (Some(action), None) => vec![action.clone()],
            (None, Some(update)) => {
                if update.is_empty() {
                    return Err(ApiError::bad_request("update must not be empty"));
                }
                if update.len() > MAX_STEPS {
                    return Err(ApiError::bad_request(format!(
                        "update supports at most {MAX_STEPS} steps (got {})",
                        update.len()
                    )));
                }
                update.clone()
            }
            (Some(_), Some(_)) => {
                return Err(ApiError::bad_request(
                    "provide exactly one of action or update",
                ));
            }
            (None, None) => {
                return Err(ApiError::bad_request("provide one of action or update"));
            }
        };

        if !self.backend.capabilities().input {
            return Err(ApiError::new(
                ErrorCode::InputUnavailable,
                "input is not available on this platform/session",
            ));
        }

        if (args.window_title.is_some() || args.window_id.is_some()) && args.app.is_none() {
            return Err(ApiError::bad_request(
                "window_title/window_id require app",
            ));
        }
        self.control.reset();
        let displays = self.all_displays()?;
        let display = self.pick_display(&displays, args.monitor_id.as_deref())?;
        let batch_started = Instant::now();
        if !args.dry_run {
            if let Some(app) = args.app.as_deref() {
                let selector = AppSelector::from_app_string(app)
                    .with_window(args.window_title.clone(), args.window_id);
                let t = Instant::now();
                let window = self.backend.activate_app(&selector)?;
                self.window_guard = Some(window);
                crate::log::info(format!(
                    "act: activate {:.1} ms",
                    t.elapsed().as_secs_f64() * 1000.0
                ));
            }
            self.backend.begin_action_frame_mark();
        }
        let deadline = Instant::now() + BATCH_DEADLINE;
        let mut results: Vec<StepResult> = Vec::new();
        let mut stop = false;

        for (index, action) in steps.iter().enumerate() {
            if self.control.is_cancelled() {
                results.push(StepResult {
                    step: index,
                    landed: Some(false),
                    error: Some(ApiError::new(
                        ErrorCode::BadRequest,
                        "cancelled by session_stop",
                    )),
                    elapsed_ms: 0,
                    plan: None,
                    timings_ms: None,
                });
                continue;
            }
            if stop {
                results.push(StepResult {
                    step: index,
                    landed: Some(false),
                    error: Some(ApiError::new(
                        ErrorCode::BadRequest,
                        "skipped: stop_on_error",
                    )),
                    elapsed_ms: 0,
                    plan: None,
                    timings_ms: None,
                });
                continue;
            }
            if Instant::now() >= deadline {
                results.push(StepResult {
                    step: index,
                    landed: Some(false),
                    error: Some(ApiError::new(
                        ErrorCode::Timeout,
                        "batch time bound exceeded",
                    )),
                    elapsed_ms: 0,
                    plan: None,
                    timings_ms: None,
                });
                continue;
            }
            let step_start = Instant::now();
            let mut plan: Option<Value> = None;
            let mut timings = StepTimings::default();
            let outcome: Result<Option<bool>, ApiError> = if args.dry_run {
                match self.plan_step(action, &display) {
                    Ok(planned) => {
                        plan = Some(planned);
                        timings.resolve_ms = step_start.elapsed().as_millis() as u64;
                        Ok(None)
                    }
                    Err(e) => Err(e),
                }
            } else {
                match self.exec_step(action, &display, args.verify) {
                    Ok((landed, measured)) => {
                        timings = measured;
                        Ok(landed)
                    }
                    Err(e) => Err(e),
                }
            };
            crate::log::info(format!(
                "act: step {} {} {:.1} ms",
                index,
                action.kind(),
                step_start.elapsed().as_secs_f64() * 1000.0
            ));
            let elapsed_ms = step_start.elapsed().as_millis() as u64;
            let outcome = match outcome {
                Ok(_) if !args.dry_run && step_start.elapsed() > STEP_BOUND => Err(ApiError::new(
                    ErrorCode::Timeout,
                    format!("step exceeded the {} ms bound", STEP_BOUND.as_millis()),
                )),
                other => other,
            };
            match outcome {
                Ok(landed) => results.push(StepResult {
                    step: index,
                    landed,
                    error: None,
                    elapsed_ms,
                    plan,
                    timings_ms: Some(timings),
                }),
                Err(e) => {
                    timings.resolve_ms = if timings.dispatch_ms == 0 && timings.verify_ms == 0 {
                        elapsed_ms
                    } else {
                        timings.resolve_ms
                    };
                    results.push(StepResult {
                        step: index,
                        landed: Some(false),
                        error: Some(e),
                        elapsed_ms,
                        plan: None,
                        timings_ms: Some(timings),
                    });
                    if args.stop_on_error {
                        stop = true;
                    }
                }
            }
        }

        let landed_all = results
            .iter()
            .all(|r| r.error.is_none() && r.landed != Some(false));
        let any_change = results.iter().any(|r| r.landed == Some(true));

        // The screen changed during the steps: drop the cached warm frame so a
        // post-action observation cannot return the pre-action image.
        if !args.dry_run {
            self.backend.invalidate_frame_cache();
        }
        let active_window = self.backend.active_window();
        let mut body = serde_json::Map::new();
        if args.dry_run {
            body.insert("dry_run".into(), json!(true));
            body.insert("landed".into(), Value::Null);
            body.insert("observed_change".into(), json!(false));
        } else {
            body.insert("landed".into(), json!(landed_all));
            body.insert("observed_change".into(), json!(any_change));
        }
        body.insert("results".into(), serde_json::to_value(&results).unwrap());
        body.insert("error".into(), Value::Null);
        body.insert(
            "active_window".into(),
            match &active_window {
                Some(w) => serde_json::to_value(w).unwrap(),
                None => Value::Null,
            },
        );
        if args.return_observation {
            // Let the UI repaint before capturing, otherwise `observation` can be the
            // pre-action frame (the "pre-repaint" trap seen with tab switches).
            let settle_ms = args
                .settle_ms
                .unwrap_or(OBSERVE_SETTLE_MS)
                .min(SETTLE_MAX_MS);
            self.sleep_cancelable(settle_ms);
            body.insert("settle_ms".into(), json!(settle_ms));
            let observe_args = ObserveArgs {
                monitor_id: Some(display.monitor_id.clone()),
                app: args.app.clone(),
                window_title: args.window_title.clone(),
                window_id: args.window_id,
                ..ObserveArgs::default()
            };
            match self.observe(&observe_args) {
                Ok(mut obs) => {
                    if let Some(obj) = obs.as_object_mut() {
                        obj.insert("ok".into(), Value::Bool(true));
                    }
                    body.insert("observation".into(), obs)
                }
                Err(e) => body.insert("observation".into(), json!({"ok": false, "error": e})),
            };
        } else {
            body.insert("observation".into(), Value::Null);
        }
        // Total wall time includes settle + the optional post-action observation.
        let total_elapsed_ms = batch_started.elapsed().as_millis() as u64;
        body.insert("elapsed_ms".into(), json!(total_elapsed_ms));
        Ok(Value::Object(body))
    }

    fn resolve_point(
        &mut self,
        target: &PointSpec,
        display: &DisplayInfo,
    ) -> Result<(f64, f64), ApiError> {
        match target {
            PointSpec::Coord { x, y, space } => {
                Ok(resolve_coord(*x, *y, *space, display.width, display.height))
            }
            PointSpec::Ref { reference } => {
                let element = self.verify_ref(reference)?;
                Ok((
                    element.frame_px[0] + element.frame_px[2] / 2.0,
                    element.frame_px[1] + element.frame_px[3] / 2.0,
                ))
            }
        }
    }

    fn verify_ref(&mut self, reference: &str) -> Result<StoredElement, ApiError> {
        let stored = self
            .stored_elements
            .get(reference)
            .cloned()
            .ok_or_else(|| ApiError::bad_request(format!("unknown element ref: {reference}")))?;
        let current = self.backend.recheck_element(stored.handle).ok_or_else(|| {
            ApiError::new(
                ErrorCode::ElementChanged,
                format!("element {reference} no longer exists"),
            )
        })?;
        let frame_moved = (0..4).any(|i| (current.frame[i] - stored.frame_pt[i]).abs() > 1.0);
        if current.role != stored.role || frame_moved {
            return Err(ApiError::new(
                ErrorCode::ElementChanged,
                format!("element {reference} changed since observe"),
            ));
        }
        Ok(stored)
    }

    /// Refuse pointer input that would land in a different window than the
    /// app/window-selected observation or act that set the guard.
    fn check_pointer_guard(&self, kind: &str, gx: f64, gy: f64) -> Result<(), ApiError> {
        let Some(expected) = self.window_guard.as_ref() else {
            return Ok(());
        };
        let Some(actual) = self.backend.window_at_point(gx, gy) else {
            return Ok(());
        };
        if window_guard_allows(expected, &actual) {
            return Ok(());
        }
        Err(window_mismatch_error(kind, expected, &actual))
    }

    /// Refuse keyboard/text input when the frontmost window is not the window
    /// selected by the last app/window-targeted observation or act.
    fn check_key_guard(&self, kind: &str) -> Result<(), ApiError> {
        let Some(expected) = self.window_guard.as_ref() else {
            return Ok(());
        };
        let Some(actual) = self.backend.active_window() else {
            return Ok(());
        };
        if window_guard_allows(expected, &actual) {
            return Ok(());
        }
        Err(window_mismatch_error(kind, expected, &actual))
    }

    fn element_roi(&self, display: &DisplayInfo, frame_px: [f64; 4]) -> Roi {
        region_roi(
            display,
            frame_px[0] + frame_px[2] / 2.0,
            frame_px[1] + frame_px[3] / 2.0,
            frame_px[2].max(60.0),
            frame_px[3].max(40.0),
        )
    }

    fn point_roi(&self, display: &DisplayInfo, px: f64, py: f64) -> Roi {
        region_roi(display, px, py, 160.0, 120.0)
    }

    fn full_roi(display: &DisplayInfo) -> Roi {
        Roi {
            x: 0,
            y: 0,
            width: display.width,
            height: display.height,
        }
    }

    fn capture_hash(&self, display: &DisplayInfo, roi: &Roi) -> Option<u64> {
        let excludes = if self.cfg.capture.exclude_self {
            self.backend.hud_windows()
        } else {
            Vec::new()
        };
        let frame = self.backend.capture(display, &excludes).ok()?;
        frame.hash_roi(roi)
    }

    fn exec_step(
        &mut self,
        action: &Action,
        display: &DisplayInfo,
        verify: bool,
    ) -> Result<(Option<bool>, StepTimings), ApiError> {
        let kind = action.kind();
        let step_started = Instant::now();
        let dispatch_ms = std::cell::Cell::new(0u64);
        let verify_ms = std::cell::Cell::new(0u64);
        macro_rules! verified {
            ($roi:expr, $body:expr) => {{
                let roi: Roi = $roi;
                let t0 = Instant::now();
                let before = if verify {
                    self.capture_hash(display, &roi)
                } else {
                    None
                };
                let before_ms = t0.elapsed().as_secs_f64() * 1000.0;
                let t1 = Instant::now();
                $body?;
                let body_ms = t1.elapsed().as_secs_f64() * 1000.0;
                dispatch_ms.set(body_ms.round() as u64);
                let vstart = Instant::now();
                let result = if verify {
                    self.await_landed(display, &roi, before)
                } else {
                    Ok(None)
                };
                verify_ms.set(vstart.elapsed().as_millis() as u64);
                crate::log::info(format!(
                    "act: verify before={:.1} body={:.1} after={:.1} ms",
                    before_ms,
                    body_ms,
                    t1.elapsed().as_secs_f64() * 1000.0 - body_ms
                ));
                result
            }};
        }

        let target_desc: String;
        let record_detail: Value;

        let outcome: Result<Option<bool>, ApiError> = match action {
            Action::Move { target } => {
                let (px, py) = self.resolve_point(target, display)?;
                let (gx, gy) = px_to_global_points(px, py, &display.out());
                let dstart = Instant::now();
                self.backend.move_pointer(gx, gy)?;
                dispatch_ms.set(dstart.elapsed().as_millis() as u64);
                target_desc = format!("move ({px:.0},{py:.0})");
                record_detail = json!({"action": kind, "x": px, "y": py});
                let landed = self
                    .backend
                    .pointer_position()
                    .map(|(cx, cy)| (cx - gx).abs() <= 2.0 && (cy - gy).abs() <= 2.0);
                Ok(landed)
            }
            Action::Click {
                target,
                button,
                count,
            } => {
                let (px, py) = self.resolve_point(target, display)?;
                let (gx, gy) = px_to_global_points(px, py, &display.out());
                self.check_pointer_guard(kind, gx, gy)?;
                target_desc = format!("click {button:?} x{count} ({px:.0},{py:.0})");
                record_detail =
                    json!({"action": kind, "button": button, "count": count, "x": px, "y": py});
                let roi = self.point_roi(display, px, py);
                verified!(roi, self.backend.click(gx, gy, *button, *count))
            }
            Action::Drag { from, to, button } => {
                let (fx, fy) = self.resolve_point(from, display)?;
                let (tx, ty) = self.resolve_point(to, display)?;
                let (fgx, fgy) = px_to_global_points(fx, fy, &display.out());
                let (tgx, tgy) = px_to_global_points(tx, ty, &display.out());
                self.check_pointer_guard(kind, fgx, fgy)?;
                target_desc = format!("drag ({fx:.0},{fy:.0})->({tx:.0},{ty:.0})");
                record_detail =
                    json!({"action": kind, "from": [fx, fy], "to": [tx, ty], "button": button});
                let roi = self.point_roi(display, tx, ty);
                verified!(roi, self.backend.drag((fgx, fgy), (tgx, tgy), *button))
            }
            Action::Scroll { target, dx, dy } => {
                let (px, py) = self.resolve_point(target, display)?;
                let (gx, gy) = px_to_global_points(px, py, &display.out());
                self.check_pointer_guard(kind, gx, gy)?;
                target_desc = format!("scroll ({px:.0},{py:.0}) dx={dx} dy={dy}");
                record_detail = json!({"action": kind, "dx": dx, "dy": dy, "x": px, "y": py});
                let roi = self.point_roi(display, px, py);
                verified!(roi, self.backend.scroll(gx, gy, *dx, *dy))
            }
            Action::Key { chord } => {
                let parsed = parse_chord(chord)?;
                self.check_key_guard(kind)?;
                target_desc = format!("key {chord:?}");
                record_detail = json!({"action": kind, "chord": chord});
                let roi = Self::full_roi(display);
                verified!(roi, self.backend.key(&parsed))
            }
            Action::Hold { chord, duration_ms } => {
                let parsed = parse_chord(chord)?;
                self.check_key_guard(kind)?;
                target_desc = format!("hold {chord:?} {}ms", duration_ms);
                record_detail = json!({"action": kind, "chord": chord, "duration_ms": duration_ms});
                let roi = Self::full_roi(display);
                let label = chord.join("+");
                let bounded = (*duration_ms).min(HOLD_MAX_MS);
                let before = if verify {
                    self.capture_hash(display, &roi)
                } else {
                    None
                };
                self.backend.key_down(&parsed)?;
                self.held.push(HeldChord {
                    label: label.clone(),
                    chord: parsed.clone(),
                });
                if *duration_ms > 0 {
                    let mut remaining = bounded;
                    while remaining > 0 && !self.control.is_cancelled() {
                        let slice = remaining.min(25);
                        std::thread::sleep(Duration::from_millis(slice));
                        remaining -= slice;
                    }
                    self.backend.key_up(&parsed)?;
                    self.held.retain(|h| h.label != label);
                }
                if verify {
                    self.await_landed(display, &roi, before)
                } else {
                    Ok(None)
                }
            }
            Action::Release { chord } => {
                self.check_key_guard(kind)?;
                if chord.is_empty() {
                    target_desc = "release all".into();
                    let released = self.release_held(None)?;
                    record_detail = json!({"action": kind, "released": released});
                } else {
                    let parsed = parse_chord(chord)?;
                    target_desc = format!("release {chord:?}");
                    let released = self.release_held(Some(&parsed))?;
                    record_detail = json!({"action": kind, "chord": chord, "released": released});
                }
                Ok(None)
            }
            Action::Type { text, delay_ms } => {
                self.check_key_guard(kind)?;
                let chars = text.chars().count().max(1) as u64;
                let requested = delay_ms.unwrap_or(self.cfg.input.type_delay_ms);
                // Keep typing inside the per-step bound (STEP_BOUND) by shortening the delay.
                let max_delay = STEP_BOUND.as_millis() as u64 / chars;
                let delay = requested.min(max_delay);
                target_desc = format!("type {} chars", text.chars().count());
                record_detail = redacted_type_detail(kind, text, self.cfg.record.include_text);
                let roi = Self::full_roi(display);
                verified!(roi, self.backend.type_text(text, delay))
            }
            Action::Focus { reference } => {
                let element = self.verify_ref(reference)?;
                target_desc = format!("focus {reference}");
                record_detail = json!({"action": kind, "ref": reference});
                let roi = self.element_roi(display, element.frame_px);
                let before_px = if verify {
                    self.capture_hash(display, &roi)
                } else {
                    None
                };
                let before_ax = if verify { self.ax_fingerprint() } else { None };
                self.backend.focus_element(element.handle)?;
                if verify {
                    if self.await_ax_change(before_ax) {
                        Ok(Some(true))
                    } else {
                        self.await_landed(display, &roi, before_px)
                    }
                } else {
                    Ok(None)
                }
            }
            Action::Press { reference } => {
                let element = self.verify_ref(reference)?;
                target_desc = format!("press {reference}");
                record_detail = json!({"action": kind, "ref": reference});
                let roi = self.element_roi(display, element.frame_px);
                let before_px = if verify {
                    self.capture_hash(display, &roi)
                } else {
                    None
                };
                let before_ax = if verify { self.ax_fingerprint() } else { None };
                self.backend.press_element(element.handle)?;
                if verify {
                    if self.await_ax_change(before_ax) {
                        Ok(Some(true))
                    } else {
                        self.await_landed(display, &roi, before_px)
                    }
                } else {
                    Ok(None)
                }
            }
            Action::ActivateApp {
                app,
                bundle_id,
                name,
                path,
                pid,
                window_title,
                window_id,
            } => {
                let selector = AppSelector::new(
                    app.clone(),
                    bundle_id.clone(),
                    name.clone(),
                    path.clone(),
                    *pid,
                )
                .with_window(window_title.clone(), *window_id);
                target_desc = format!("activate_app {}", selector.describe());
                record_detail = json!({"action": kind, "selector": selector.describe()});
                let dstart = Instant::now();
                let window = self.backend.activate_app(&selector)?;
                dispatch_ms.set(dstart.elapsed().as_millis() as u64);
                self.window_guard = Some(window.clone());
                Ok(Some(window.matches_selector(&selector)))
            }
            Action::OpenApp {
                app,
                bundle_id,
                name,
                path,
                pid,
                window_title,
                window_id,
            } => {
                let selector = AppSelector::new(
                    app.clone(),
                    bundle_id.clone(),
                    name.clone(),
                    path.clone(),
                    *pid,
                )
                .with_window(window_title.clone(), *window_id);
                target_desc = format!("open_app {}", selector.describe());
                record_detail = json!({"action": kind, "selector": selector.describe()});
                let dstart = Instant::now();
                let window = self.backend.open_app(&selector)?;
                dispatch_ms.set(dstart.elapsed().as_millis() as u64);
                self.window_guard = Some(window.clone());
                Ok(Some(window.matches_selector(&selector)))
            }
            Action::Wait { ms } => {
                let bounded = (*ms).min(STEP_BOUND.as_millis() as u64);
                target_desc = format!("wait {bounded}ms");
                record_detail = json!({"action": kind, "ms": bounded});
                self.sleep_cancelable(bounded);
                Ok(Some(true))
            }
        };

        let elapsed_ms = step_started.elapsed().as_millis() as u64;
        let mut act_detail = record_detail.clone();
        if let Some(obj) = act_detail.as_object_mut() {
            obj.insert("elapsed_ms".into(), json!(elapsed_ms));
        }

        match &outcome {
            Ok(landed) => {
                self.emit(
                    FactKind::Act,
                    Some(target_desc.clone()),
                    *landed,
                    None,
                    None,
                    Some(act_detail.clone()),
                );
                self.emit(
                    FactKind::ActResult,
                    Some(target_desc.clone()),
                    *landed,
                    None,
                    None,
                    Some(json!({"action": kind, "elapsed_ms": elapsed_ms})),
                );
                self.hud.set_status(format!("skydrive · {kind}"));
            }
            Err(e) => {
                self.emit(
                    FactKind::Act,
                    Some(target_desc.clone()),
                    Some(false),
                    Some(e.code.as_str().to_string()),
                    None,
                    Some(act_detail.clone()),
                );
                self.emit(
                    FactKind::ActResult,
                    Some(target_desc.clone()),
                    Some(false),
                    Some(e.code.as_str().to_string()),
                    None,
                    Some(json!({"action": kind, "elapsed_ms": elapsed_ms})),
                );
            }
        }
        let total_ms = step_started.elapsed().as_millis() as u64;
        let dispatch = dispatch_ms.get();
        let verified_ms = verify_ms.get();
        let timings = StepTimings {
            resolve_ms: total_ms.saturating_sub(dispatch.saturating_add(verified_ms)),
            dispatch_ms: dispatch,
            verify_ms: verified_ms,
        };
        outcome.map(|landed| (landed, timings))
    }

    /// Dry-run counterpart of `exec_step`: resolve and validate a step exactly
    /// like the live path (refs, guards, coordinates, chords) but touch nothing.
    fn plan_step(&mut self, action: &Action, display: &DisplayInfo) -> Result<Value, ApiError> {
        let kind = action.kind();
        match action {
            Action::Move { target } => {
                let (px, py) = self.resolve_point(target, display)?;
                Ok(json!({"action": kind, "x": px, "y": py}))
            }
            Action::Click {
                target,
                button,
                count,
            } => {
                let (px, py) = self.resolve_point(target, display)?;
                let (gx, gy) = px_to_global_points(px, py, &display.out());
                self.check_pointer_guard(kind, gx, gy)?;
                Ok(json!({
                    "action": kind,
                    "button": button,
                    "count": count,
                    "x": px,
                    "y": py
                }))
            }
            Action::Drag { from, to, button } => {
                let (fx, fy) = self.resolve_point(from, display)?;
                let (tx, ty) = self.resolve_point(to, display)?;
                let (fgx, fgy) = px_to_global_points(fx, fy, &display.out());
                self.check_pointer_guard(kind, fgx, fgy)?;
                Ok(json!({
                    "action": kind,
                    "button": button,
                    "from": [fx, fy],
                    "to": [tx, ty]
                }))
            }
            Action::Scroll { target, dx, dy } => {
                let (px, py) = self.resolve_point(target, display)?;
                let (gx, gy) = px_to_global_points(px, py, &display.out());
                self.check_pointer_guard(kind, gx, gy)?;
                Ok(json!({"action": kind, "x": px, "y": py, "dx": dx, "dy": dy}))
            }
            Action::Key { chord } => {
                let parsed = parse_chord(chord)?;
                self.check_key_guard(kind)?;
                let _ = parsed;
                Ok(json!({"action": kind, "chord": chord}))
            }
            Action::Hold { chord, duration_ms } => {
                let parsed = parse_chord(chord)?;
                self.check_key_guard(kind)?;
                let _ = parsed;
                Ok(json!({
                    "action": kind,
                    "chord": chord,
                    "duration_ms": (*duration_ms).min(HOLD_MAX_MS)
                }))
            }
            Action::Release { chord } => {
                if !chord.is_empty() {
                    let _ = parse_chord(chord)?;
                }
                self.check_key_guard(kind)?;
                Ok(json!({"action": kind, "chord": chord}))
            }
            Action::Type { text, delay_ms } => {
                self.check_key_guard(kind)?;
                let chars = text.chars().count().max(1) as u64;
                let requested = delay_ms.unwrap_or(self.cfg.input.type_delay_ms);
                let max_delay = STEP_BOUND.as_millis() as u64 / chars;
                let delay = requested.min(max_delay);
                Ok(json!({
                    "action": kind,
                    "chars": text.chars().count(),
                    "delay_ms": delay
                }))
            }
            Action::Focus { reference } | Action::Press { reference } => {
                let element = self.verify_ref(reference)?;
                Ok(json!({
                    "action": kind,
                    "ref": reference,
                    "role": element.role
                }))
            }
            Action::ActivateApp {
                app,
                bundle_id,
                name,
                path,
                pid,
                window_title,
                window_id,
            }
            | Action::OpenApp {
                app,
                bundle_id,
                name,
                path,
                pid,
                window_title,
                window_id,
            } => {
                let selector = AppSelector::new(
                    app.clone(),
                    bundle_id.clone(),
                    name.clone(),
                    path.clone(),
                    *pid,
                )
                .with_window(window_title.clone(), *window_id);
                if selector.is_empty() {
                    return Err(ApiError::bad_request(format!(
                        "{kind} needs app, bundle_id, name, path, or pid"
                    )));
                }
                Ok(json!({"action": kind, "selector": selector.describe()}))
            }
            Action::Wait { ms } => {
                let bounded = (*ms).min(STEP_BOUND.as_millis() as u64);
                Ok(json!({"action": kind, "ms": bounded}))
            }
        }
    }

    /// Fingerprint of the currently known elements' accessibility state, used as an
    /// additional "did it land?" signal for `press` / `focus` (AXPress often produces
    /// no pixel change in the element's own bbox).
    fn ax_fingerprint(&self) -> Option<u64> {
        if self.stored_elements.is_empty() {
            return None;
        }
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        let mut mix = |bytes: &[u8]| {
            for b in bytes {
                hash ^= *b as u64;
                hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
        };
        for (reference, stored) in &self.stored_elements {
            mix(reference.as_bytes());
            match self.backend.recheck_element(stored.handle) {
                Some(cur) => {
                    mix(cur.role.as_bytes());
                    mix(cur.title.as_bytes());
                    mix(cur.value.unwrap_or_default().as_bytes());
                    mix(&[cur.enabled as u8, cur.focused as u8, cur.secure as u8]);
                    for v in cur.frame {
                        mix(&v.to_bits().to_le_bytes());
                    }
                }
                None => mix(b"gone"),
            }
        }
        Some(hash)
    }

    fn await_ax_change(&self, before: Option<u64>) -> bool {
        let Some(before) = before else { return false };
        let start = Instant::now();
        loop {
            if self.control.is_cancelled() {
                return false;
            }
            if self.ax_fingerprint().is_some_and(|now| now != before) {
                return true;
            }
            if start.elapsed() >= VERIFY_WINDOW {
                return false;
            }
            std::thread::sleep(VERIFY_POLL);
        }
    }

    fn await_landed(
        &self,
        display: &DisplayInfo,
        roi: &Roi,
        before: Option<u64>,
    ) -> Result<Option<bool>, ApiError> {
        let Some(before_hash) = before else {
            return Ok(None);
        };
        let start = Instant::now();
        loop {
            if self.control.is_cancelled() {
                return Ok(None);
            }
            // The capture itself waits briefly for a post-action stream frame,
            // so check before sleeping rather than paying an extra poll delay.
            if let Some(after) = self.capture_hash(display, roi) {
                if after != before_hash {
                    return Ok(Some(true));
                }
            }
            if start.elapsed() >= VERIFY_WINDOW {
                return Ok(Some(false));
            }
            std::thread::sleep(VERIFY_POLL);
        }
    }

    fn release_held(&mut self, target: Option<&Chord>) -> Result<usize, ApiError> {
        let to_release: Vec<HeldChord> = match target {
            Some(chord) => self
                .held
                .iter()
                .filter(|h| h.chord.key == chord.key && h.chord.modifiers == chord.modifiers)
                .cloned()
                .collect(),
            None => self.held.clone(),
        };
        let mut released = 0;
        for held in to_release {
            self.backend.key_up(&held.chord)?;
            released += 1;
        }
        match target {
            Some(chord) => self
                .held
                .retain(|h| !(h.chord.key == chord.key && h.chord.modifiers == chord.modifiers)),
            None => self.held.clear(),
        }
        Ok(released)
    }

    fn session_stop(&mut self, _args: SessionStopArgs) -> Value {
        let released = self.release_held(None).unwrap_or(0);
        self.emit(
            FactKind::ActResult,
            Some("session_stop".into()),
            Some(true),
            None,
            None,
            Some(json!({"released": released})),
        );
        json!({
            "released": released,
            "held_inputs": Vec::<String>::new(),
        })
    }

    fn overlay_annotate(&mut self, args: OverlayArgs) -> Reply {
        let displays = self.backend.displays().unwrap_or_default();
        let display = args
            .monitor_id
            .as_deref()
            .and_then(|wanted| {
                displays
                    .iter()
                    .find(|d| d.monitor_id == wanted || d.display_id == wanted)
            })
            .or_else(|| displays.iter().find(|d| d.primary))
            .or_else(|| displays.first())
            .cloned();
        let (mut shapes, mut skipped) = (Vec::new(), 0usize);
        for raw in &args.shapes {
            match parse_overlay_shape(raw, display.as_ref()) {
                Some(shape) => shapes.push(shape),
                None => skipped += 1,
            }
        }
        let hover_to_clear = args.hover_to_clear.unwrap_or(false);
        let count = shapes.len();
        self.hud.set_overlay(
            shapes,
            args.shapes.clone(),
            hover_to_clear,
            args.auto_clear_ms,
        );
        self.revision += 1;
        Reply::ok(json!({
            "monitor_id": display.as_ref().map(|d| d.monitor_id.clone()),
            "shapes": count,
            "skipped": skipped,
            "hover_to_clear": hover_to_clear,
            "auto_clear_ms": args.auto_clear_ms,
            "applied": self.hud.is_visible(),
            "note": if self.hud.is_visible() { Value::Null } else { json!("hud is disabled; shapes stored only") },
        }))
    }

    // -------------------------------------------------------------- recording

    fn ensure_recording(&mut self) -> Result<(String, String), ApiError> {
        match self.recorder.start() {
            Ok(started) => {
                self.record_degraded = None;
                crate::log::info(format!("recording started: {}", started.dir.display()));
                self.emit(
                    FactKind::RecordStart,
                    Some(started.id.clone()),
                    None,
                    None,
                    None,
                    Some(json!({"dir": started.dir.display().to_string()})),
                );
                Ok((started.id, started.dir.display().to_string()))
            }
            Err(e) => {
                self.record_degraded = Some(e.message.clone());
                Err(e)
            }
        }
    }

    fn handle_record_start(&mut self) -> Reply {
        if self.recorder.is_active() {
            let dir = self
                .recorder
                .active_dir()
                .map(|p| p.display().to_string())
                .unwrap_or_default();
            let id = self
                .recorder
                .status_json()
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            return Reply::ok(json!({"id": id, "dir": dir, "already_active": true}));
        }
        match self.ensure_recording() {
            Ok((id, dir)) => Reply::ok(json!({"id": id, "dir": dir})),
            Err(e) => Reply::err(e),
        }
    }

    fn handle_record_stop(&mut self) -> Reply {
        if !self.recorder.is_active() {
            return Reply::err(ApiError::bad_request("no active recording"));
        }
        let displays = self.backend.displays().unwrap_or_default();
        let meta = RecordingMeta {
            version: 1,
            started_at: now_rfc3339(),
            ended_at: None,
            monitors: displays
                .iter()
                .map(|d| serde_json::to_value(d.out()).unwrap_or(Value::Null))
                .collect(),
            capabilities: serde_json::to_value(self.backend.capabilities()).ok(),
            skydrive_version: VERSION.to_string(),
            ..RecordingMeta::default()
        };
        let id = self
            .recorder
            .status_json()
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        self.emit(
            FactKind::RecordStop,
            Some(id.clone()),
            None,
            None,
            None,
            None,
        );
        match self.recorder.stop(meta) {
            Ok(summary) => {
                crate::log::info(format!(
                    "recording stopped: {} events={} frames={} dropped={}",
                    summary.id, summary.events, summary.frames, summary.dropped
                ));
                Reply::ok(json!({
                    "id": summary.id,
                    "dir": summary.dir,
                    "bytes": summary.bytes,
                    "events": summary.events,
                    "frames": summary.frames,
                    "dropped": summary.dropped,
                }))
            }
            Err(e) => Reply::err(e),
        }
    }

    /// Called on `daemon stop --final`: close any recording cleanly and emit StopFinal.
    pub fn finalize(&mut self) {
        if self.recorder.is_active() {
            let displays = self.backend.displays().unwrap_or_default();
            let meta = RecordingMeta {
                version: 1,
                started_at: now_rfc3339(),
                ended_at: None,
                monitors: displays
                    .iter()
                    .map(|d| serde_json::to_value(d.out()).unwrap_or(Value::Null))
                    .collect(),
                capabilities: serde_json::to_value(self.backend.capabilities()).ok(),
                skydrive_version: VERSION.to_string(),
                ..RecordingMeta::default()
            };
            let _ = self.recorder.stop(meta);
        }
        self.emit(FactKind::StopFinal, None, None, None, None, None);
    }
}

/// Parse one overlay shape: coordinates are primary-monitor screenshot pixels, or
/// normalized (`"space":"norm"`) relative to that monitor.
fn parse_overlay_shape(
    raw: &Value,
    display: Option<&DisplayInfo>,
) -> Option<crate::daemon::hud::OverlayShape> {
    use crate::daemon::hud::OverlayShape;
    let normalized = raw.get("space").and_then(Value::as_str) == Some("norm");
    let (width_px, height_px, scale, origin_x, origin_y) = match display {
        Some(d) => (
            d.width as f64,
            d.height as f64,
            d.scale,
            d.origin_x,
            d.origin_y,
        ),
        None => (1000.0, 1000.0, 1.0, 0.0, 0.0),
    };
    let to_global = |x: f64, y: f64| -> (f64, f64) {
        let (px, py) = if normalized {
            (x * width_px, y * height_px)
        } else {
            (x, y)
        };
        (origin_x + px / scale, origin_y + py / scale)
    };
    let number = |v: &Value, key: &str| v.get(key).and_then(Value::as_f64);

    if let Some(circle) = raw.get("circle") {
        let x = number(circle, "x")?;
        let y = number(circle, "y")?;
        let r = number(circle, "r")?;
        let (gx, gy) = to_global(x, y);
        let gr = if normalized { r * width_px } else { r } / scale;
        return Some(OverlayShape::Circle {
            x: gx,
            y: gy,
            r: gr,
        });
    }
    if let Some(b) = raw.get("box") {
        let x = number(b, "x")?;
        let y = number(b, "y")?;
        let w = number(b, "width").or_else(|| number(b, "w"))?;
        let h = number(b, "height").or_else(|| number(b, "h"))?;
        let (gx, gy) = to_global(x, y);
        let gw = if normalized { w * width_px } else { w } / scale;
        let gh = if normalized { h * height_px } else { h } / scale;
        return Some(OverlayShape::Box {
            x: gx,
            y: gy,
            w: gw,
            h: gh,
        });
    }
    if let Some(a) = raw.get("arrow") {
        let from = a.get("from")?;
        let to = a.get("to")?;
        let from = to_global(number(from, "x")?, number(from, "y")?);
        let to = to_global(number(to, "x")?, number(to, "y")?);
        return Some(OverlayShape::Arrow { from, to });
    }
    None
}

fn binary_stamp() -> String {
    let exe = std::env::current_exe().ok();
    let meta = exe.as_deref().and_then(|p| std::fs::metadata(p).ok());
    match meta {
        Some(m) => {
            let mtime = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            format!("{}:{}", m.len(), mtime)
        }
        None => "unknown".to_string(),
    }
}

fn write_permission_marker() {
    let marker = paths::support_dir().join("permissions_prompted");
    if let Some(parent) = marker.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&marker, binary_stamp());
}

fn region_roi(display: &DisplayInfo, cx: f64, cy: f64, w: f64, h: f64) -> Roi {
    let width = (w.round() as i64).clamp(8, display.width as i64);
    let height = (h.round() as i64).clamp(8, display.height as i64);
    let x = (cx - width as f64 / 2.0)
        .round()
        .clamp(0.0, (display.width as i64 - width) as f64) as i64;
    let y = (cy - height as f64 / 2.0)
        .round()
        .clamp(0.0, (display.height as i64 - height) as f64) as i64;
    Roi {
        x,
        y,
        width: width as u32,
        height: height as u32,
    }
}

fn truncate_chars(input: &str, limit: usize) -> String {
    if limit == 0 {
        return String::new();
    }
    input.chars().take(limit).collect()
}

impl ErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            ErrorCode::NoDisplay => "no_display",
            ErrorCode::CaptureDenied => "capture_denied",
            ErrorCode::AccessibilityDenied => "accessibility_denied",
            ErrorCode::InputUnavailable => "input_unavailable",
            ErrorCode::ElementChanged => "element_changed",
            ErrorCode::WindowMismatch => "window_mismatch",
            ErrorCode::Timeout => "timeout",
            ErrorCode::DaemonUnavailable => "daemon_unavailable",
            ErrorCode::BadRequest => "bad_request",
        }
    }
}

// Used by the server loop to share one daemon across connections.
pub type SharedDaemon = Arc<std::sync::Mutex<Daemon>>;

/// Whether input aimed at `expected` may reach `actual`: the same process and
/// the same window (by id, or by title when ids are unavailable). Higher-layer
/// windows of the same process (menus, popovers, sheets) are allowed.
fn window_guard_allows(expected: &ActiveWindowOut, actual: &ActiveWindowOut) -> bool {
    if expected.pid != actual.pid {
        return false;
    }
    match (expected.window_id, actual.window_id) {
        (Some(a), Some(b)) => a == b || actual.layer.unwrap_or(0) > 0,
        _ => match (&expected.title, &actual.title) {
            (Some(a), Some(b)) => a == b,
            _ => false,
        },
    }
}

fn window_mismatch_error(
    kind: &str,
    expected: &ActiveWindowOut,
    actual: &ActiveWindowOut,
) -> ApiError {
    ApiError::new(
        ErrorCode::WindowMismatch,
        format!(
            "refusing {kind}: input would reach app={:?} name={:?} title={:?} window_id={:?}, but the selected window is app={:?} name={:?} title={:?} window_id={:?}; re-observe with app + window_title/window_id and activate that window first",
            actual.app, actual.name, actual.title, actual.window_id,
            expected.app, expected.name, expected.title, expected.window_id
        ),
    )
}

/// Compact active-window description stored in facts/events (never in API replies).
fn active_window_detail(window: Option<&ActiveWindowOut>) -> Value {
    match window {
        Some(w) => json!({
            "app": w.app,
            "name": w.name,
            "pid": w.pid,
            "title": w.title,
            "window_id": w.window_id,
            "source": w.source,
        }),
        None => Value::Null,
    }
}
