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
    MAX_STEPS, crop_rgba, downscale_rgba, global_points_to_px, hash_bytes, px_to_global_points,
    resolve_coord, validate_roi,
};
use crate::daemon::hud::{Hud, HudServer};
use crate::keys::{Chord, parse_chord};
use crate::paths;
use crate::platform::{Backend, DisplayInfo, Frame, default_backend};
use crate::png_util::encode_png;
use crate::record::writer::{Recorder, RecordingMeta, redacted_type_detail};
use crate::ring::Ring;

const RING_CAPACITY: usize = 512;
const BATCH_DEADLINE: Duration = Duration::from_secs(25);
const HOLD_MAX_MS: u64 = 2000;
const VERIFY_WINDOW: Duration = Duration::from_millis(300);
const VERIFY_POLL: Duration = Duration::from_millis(30);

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

pub struct Daemon {
    pub backend: Box<dyn Backend>,
    pub cfg: Config,
    pub ring: Ring,
    pub revision: u64,
    pub started_at: chrono::DateTime<chrono::Utc>,
    pub started_instant: Instant,
    pub held: Vec<HeldChord>,
    pub stored_elements: HashMap<String, StoredElement>,
    observation_counter: u64,
    pub recorder: Recorder,
    pub hud: Hud,
    pub stop_final: bool,
    pub record_degraded: Option<String>,
    pub pid: u32,
    pub socket_path: String,
}

impl Daemon {
    /// Must be called on the process main thread (the HUD overlay lives there).
    pub fn new(cfg: Config) -> (Self, Option<HudServer>) {
        let recorder = Recorder::new(cfg.record.clone());
        let mut backend = default_backend();
        backend.configure(&cfg);
        let mut ui = cfg.ui.clone();
        if backend.name() == "fake" {
            // The test backend never creates desktop windows.
            ui.hud = false;
            ui.hud_style = "off".into();
        }
        let (hud, hud_server) = Hud::new(&ui);
        let mut daemon = Self {
            backend,
            cfg,
            ring: Ring::new(RING_CAPACITY),
            revision: 0,
            started_at: chrono::Utc::now(),
            started_instant: Instant::now(),
            held: Vec::new(),
            stored_elements: HashMap::new(),
            observation_counter: 0,
            recorder,
            hud,
            stop_final: false,
            record_degraded: None,
            pid: std::process::id(),
            socket_path: paths::socket_path().display().to_string(),
        };
        daemon.emit(FactKind::Start, None, None, None, None, None);
        (daemon, hud_server)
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
        fact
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

    fn doctor(&self) -> Value {
        let displays = self.backend.displays().unwrap_or_default();
        let perms = self.backend.permissions();
        let mut measured = json!({});
        if perms.screen_recording && !displays.is_empty() {
            let excludes = if self.cfg.capture.exclude_self {
                self.backend.hud_windows()
            } else {
                Vec::new()
            };
            let start = Instant::now();
            if let Ok(frame) = self.backend.capture(&displays[0], &excludes) {
                measured = json!({
                    "capture_ms": start.elapsed().as_secs_f64() * 1000.0,
                    "capture_width": frame.width,
                    "capture_height": frame.height,
                });
            }
        }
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
            "config_path": paths::config_path().display().to_string(),
            "recordings_dir": self.cfg.record.recordings_dir().display().to_string(),
        })
    }

    // --------------------------------------------------------------- observe

    fn handle_observe(&mut self, args: ObserveArgs) -> Reply {
        match self.observe(&args) {
            Ok(value) => Reply::ok(value),
            Err(e) => Reply::err(e),
        }
    }

    fn observe(&mut self, args: &ObserveArgs) -> Result<Value, ApiError> {
        let displays = self.all_displays()?;
        let display = self.pick_display(&displays, args.monitor_id.as_deref())?;
        let excludes = if self.cfg.capture.exclude_self {
            self.backend.hud_windows()
        } else {
            Vec::new()
        };
        let frame = self.backend.capture(&display, &excludes)?;

        let (source_frame, roi_origin) = match args.roi {
            Some(roi) => {
                let r = validate_roi(&roi, frame.width, frame.height)?;
                let rgba = crop_rgba(&frame.rgba, frame.width, frame.height, &r)?;
                (
                    Frame {
                        width: r.width,
                        height: r.height,
                        rgba,
                    },
                    Some([r.x, r.y]),
                )
            }
            None => (frame, None),
        };

        let (out_rgba, out_w, out_h) = match args.max_size {
            Some([mw, mh]) => downscale_rgba(
                &source_frame.rgba,
                source_frame.width,
                source_frame.height,
                mw,
                mh,
            ),
            None => (
                source_frame.rgba.clone(),
                source_frame.width,
                source_frame.height,
            ),
        };

        let mut elements: Vec<ElementOut> = Vec::new();
        let mut focused: Option<FocusedOut> = None;
        let mut stored: HashMap<String, StoredElement> = HashMap::new();

        if args.include_semantics && self.backend.capabilities().semantics {
            if let Ok(raw_elements) = self.backend.active_window_elements() {
                for (index, raw) in raw_elements.into_iter().enumerate() {
                    let reference = format!("e{}", index + 1);
                    let (px, py) = global_points_to_px(raw.frame[0], raw.frame[1], &display.out());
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
        self.stored_elements = stored;

        self.observation_counter += 1;
        let observation_id = format!("obs-{:06}", self.observation_counter);
        let captured_at = now_rfc3339();

        let mut png_bytes: Option<Vec<u8>> = None;
        if args.include_image {
            let png = encode_png(&out_rgba, out_w, out_h)?;
            png_bytes = Some(png);
        }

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
                "width": out_w,
                "height": out_h,
                "roi_origin": roi_origin,
                "elements": elements.len(),
            })),
        );

        if let Some(png) = &png_bytes {
            self.recorder.record_frame(&observation_id, png, "png");
        }

        let image = ImageMeta {
            width: out_w,
            height: out_h,
            scale: display.scale,
            origin_x: display.origin_x,
            origin_y: display.origin_y,
            roi_origin,
            source_width: if out_w != source_frame.width {
                Some(source_frame.width)
            } else {
                None
            },
            source_height: if out_h != source_frame.height {
                Some(source_frame.height)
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
        out.insert("captured_at".into(), json!(captured_at));
        out.insert("degraded".into(), json!(self.degraded_list(&displays)));
        out.insert("observation_id".into(), json!(observation_id));
        out.insert("format".into(), json!("png"));
        out.insert(
            "bytes".into(),
            json!(png_bytes.as_ref().map(|b| b.len()).unwrap_or(0)),
        );
        if let Some(png) = png_bytes {
            out.insert(
                "image_b64".into(),
                json!(base64::engine::general_purpose::STANDARD.encode(png)),
            );
            out.insert("image_mime".into(), json!("image/png"));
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

        let displays = self.all_displays()?;
        let display = self.pick_display(&displays, args.monitor_id.as_deref())?;
        let deadline = Instant::now() + BATCH_DEADLINE;
        let mut results: Vec<StepResult> = Vec::new();
        let mut stop = false;

        for (index, action) in steps.iter().enumerate() {
            if stop {
                results.push(StepResult {
                    step: index,
                    landed: Some(false),
                    error: Some(ApiError::new(
                        ErrorCode::BadRequest,
                        "skipped: stop_on_error",
                    )),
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
                });
                continue;
            }
            let outcome = self.exec_step(action, &display, args.verify);
            match outcome {
                Ok(landed) => results.push(StepResult {
                    step: index,
                    landed,
                    error: None,
                }),
                Err(e) => {
                    results.push(StepResult {
                        step: index,
                        landed: Some(false),
                        error: Some(e),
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

        let mut body = serde_json::Map::new();
        body.insert("landed".into(), json!(landed_all));
        body.insert("observed_change".into(), json!(any_change));
        body.insert("results".into(), serde_json::to_value(&results).unwrap());
        body.insert("error".into(), Value::Null);
        if args.return_observation {
            let observe_args = ObserveArgs {
                monitor_id: Some(display.monitor_id.clone()),
                ..ObserveArgs::default()
            };
            match self.observe(&observe_args) {
                Ok(obs) => body.insert("observation".into(), obs),
                Err(e) => body.insert("observation".into(), json!({"ok": false, "error": e})),
            };
        } else {
            body.insert("observation".into(), Value::Null);
        }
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
        let crop = crop_rgba(&frame.rgba, frame.width, frame.height, roi).ok()?;
        Some(hash_bytes(&crop))
    }

    fn exec_step(
        &mut self,
        action: &Action,
        display: &DisplayInfo,
        verify: bool,
    ) -> Result<Option<bool>, ApiError> {
        macro_rules! verified {
            ($roi:expr, $body:expr) => {{
                let roi: Roi = $roi;
                let before = if verify {
                    self.capture_hash(display, &roi)
                } else {
                    None
                };
                $body?;
                if verify {
                    self.await_landed(display, &roi, before)
                } else {
                    Ok(None)
                }
            }};
        }

        let kind = action.kind();
        let mut target_desc: String;
        let mut record_detail: Value;

        let outcome: Result<Option<bool>, ApiError> = match action {
            Action::Move { target } => {
                let (px, py) = self.resolve_point(target, display)?;
                let (gx, gy) = px_to_global_points(px, py, &display.out());
                self.backend.move_pointer(gx, gy)?;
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
                target_desc = format!("drag ({fx:.0},{fy:.0})->({tx:.0},{ty:.0})");
                record_detail =
                    json!({"action": kind, "from": [fx, fy], "to": [tx, ty], "button": button});
                let roi = self.point_roi(display, tx, ty);
                verified!(roi, self.backend.drag((fgx, fgy), (tgx, tgy), *button))
            }
            Action::Scroll { target, dx, dy } => {
                let (px, py) = self.resolve_point(target, display)?;
                let (gx, gy) = px_to_global_points(px, py, &display.out());
                target_desc = format!("scroll ({px:.0},{py:.0}) dx={dx} dy={dy}");
                record_detail = json!({"action": kind, "dx": dx, "dy": dy, "x": px, "y": py});
                let roi = self.point_roi(display, px, py);
                verified!(roi, self.backend.scroll(gx, gy, *dx, *dy))
            }
            Action::Key { chord } => {
                let parsed = parse_chord(chord)?;
                target_desc = format!("key {chord:?}");
                record_detail = json!({"action": kind, "chord": chord});
                let roi = Self::full_roi(display);
                verified!(roi, self.backend.key(&parsed))
            }
            Action::Hold { chord, duration_ms } => {
                let parsed = parse_chord(chord)?;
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
                    std::thread::sleep(Duration::from_millis(bounded));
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
                let delay = delay_ms.unwrap_or(self.cfg.input.type_delay_ms);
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
                verified!(roi, self.backend.focus_element(element.handle))
            }
            Action::Press { reference } => {
                let element = self.verify_ref(reference)?;
                target_desc = format!("press {reference}");
                record_detail = json!({"action": kind, "ref": reference});
                let roi = self.element_roi(display, element.frame_px);
                verified!(roi, self.backend.press_element(element.handle))
            }
        };

        match &outcome {
            Ok(landed) => {
                self.emit(
                    FactKind::Act,
                    Some(target_desc.clone()),
                    *landed,
                    None,
                    None,
                    Some(record_detail.clone()),
                );
                self.emit(
                    FactKind::ActResult,
                    Some(target_desc.clone()),
                    *landed,
                    None,
                    None,
                    None,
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
                    Some(record_detail.clone()),
                );
                self.emit(
                    FactKind::ActResult,
                    Some(target_desc.clone()),
                    Some(false),
                    Some(e.code.as_str().to_string()),
                    None,
                    None,
                );
            }
        }
        outcome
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
            std::thread::sleep(VERIFY_POLL);
            if let Some(after) = self.capture_hash(display, roi) {
                if after != before_hash {
                    return Ok(Some(true));
                }
            }
            if start.elapsed() >= VERIFY_WINDOW {
                return Ok(Some(false));
            }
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
        let count = args.shapes.len();
        self.hud.annotate(args.shapes, args.auto_clear_ms);
        self.revision += 1;
        Reply::ok(json!({
            "shapes": count,
            "applied": self.hud.is_visible(),
            "note": if self.hud.is_visible() { Value::Null } else { json!("hud not visible; shapes stored only") },
        }))
    }

    // -------------------------------------------------------------- recording

    fn ensure_recording(&mut self) -> Result<(String, String), ApiError> {
        match self.recorder.start() {
            Ok(started) => {
                self.record_degraded = None;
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
            Ok(summary) => Reply::ok(json!({
                "id": summary.id,
                "dir": summary.dir,
                "bytes": summary.bytes,
                "events": summary.events,
                "frames": summary.frames,
                "dropped": summary.dropped,
            })),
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
            ErrorCode::Timeout => "timeout",
            ErrorCode::DaemonUnavailable => "daemon_unavailable",
            ErrorCode::BadRequest => "bad_request",
        }
    }
}

// Used by the server loop to share one daemon across connections.
pub type SharedDaemon = Arc<std::sync::Mutex<Daemon>>;
