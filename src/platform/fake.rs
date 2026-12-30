// 0BSD — see LICENSE.
//! Deterministic in-memory backend for tests (`SKYDRIVE_BACKEND=fake`).
//!
//! Fixture (all optional, read fresh on every call so tests can mutate them):
//! * `SKYDRIVE_FAKE_LOG`    — actions are appended here as JSON lines.
//! * `SKYDRIVE_FAKE_ELEMENTS` — JSON array of `{role,title,frame:[x,y,w,h],enabled,value,secure}`.
//! * `SKYDRIVE_FAKE_STATIC=1` — captures never change (for landed:false tests).
//! * `SKYDRIVE_FAKE_NO_DISPLAY=1` — `displays()` returns empty (no_display tests).
//! * `SKYDRIVE_FAKE_NO_CAPTURE=1` — `capture()` fails with capture_denied.

use std::collections::HashSet;
use std::io::Write;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Deserialize;
use serde_json::json;

use super::{Backend, DisplayInfo, Frame, Permissions, RawElement};
use crate::api::{ActiveWindowOut, ApiError, AppSelector, Button, Capabilities, ErrorCode};
use crate::keys::Chord;

#[derive(Debug, Clone, Deserialize)]
struct FakeElement {
    role: String,
    #[serde(default)]
    title: String,
    frame: [f64; 4],
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default)]
    value: Option<String>,
    #[serde(default)]
    secure: bool,
    #[serde(default)]
    focused: bool,
}

fn default_true() -> bool {
    true
}

pub struct FakeBackend {
    action_counter: AtomicU64,
    pointer: Mutex<(f64, f64)>,
    static_frames: bool,
    no_display: bool,
    no_capture: bool,
    slow_ms: u64,
    blink_cursor: bool,
    capture_calls: AtomicU64,
    displays_override: Mutex<Option<Vec<DisplayInfo>>>,
    pressed: Mutex<HashSet<u64>>,
    focused_override: Mutex<Option<u64>>,
    active_window_override: Mutex<Option<ActiveWindowOut>>,
}

fn env_flag(name: &str) -> bool {
    matches!(std::env::var(name).as_deref(), Ok("1") | Ok("true"))
}

impl FakeBackend {
    pub fn from_env() -> Self {
        let displays_override = std::env::var("SKYDRIVE_FAKE_DISPLAYS")
            .ok()
            .and_then(|raw| serde_json::from_str::<Vec<serde_json::Value>>(&raw).ok())
            .map(|items| {
                items
                    .into_iter()
                    .enumerate()
                    .map(|(i, v)| DisplayInfo {
                        monitor_id: v["monitor_id"]
                            .as_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| format!("fake-{i}")),
                        display_id: v["display_id"]
                            .as_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| format!("display-{i}")),
                        width: v["width"].as_u64().unwrap_or(800) as u32,
                        height: v["height"].as_u64().unwrap_or(600) as u32,
                        scale: v["scale"].as_f64().unwrap_or(1.0),
                        origin_x: v["origin_x"].as_f64().unwrap_or(0.0),
                        origin_y: v["origin_y"].as_f64().unwrap_or(0.0),
                        primary: v["primary"].as_bool().unwrap_or(i == 0),
                    })
                    .collect::<Vec<_>>()
            });
        Self {
            action_counter: AtomicU64::new(0),
            pointer: Mutex::new((400.0, 300.0)),
            static_frames: env_flag("SKYDRIVE_FAKE_STATIC"),
            no_display: env_flag("SKYDRIVE_FAKE_NO_DISPLAY"),
            no_capture: env_flag("SKYDRIVE_FAKE_NO_CAPTURE"),
            slow_ms: std::env::var("SKYDRIVE_FAKE_SLOW_MS")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0),
            blink_cursor: env_flag("SKYDRIVE_FAKE_BLINK_CURSOR"),
            capture_calls: AtomicU64::new(0),
            displays_override: Mutex::new(displays_override),
            pressed: Mutex::new(HashSet::new()),
            focused_override: Mutex::new(None),
            active_window_override: Mutex::new(None),
        }
    }

    /// `SKYDRIVE_FAKE_ACTIVE_WINDOW` (JSON) overrides the default fixture window.
    fn fixture_active_window() -> ActiveWindowOut {
        if let Ok(raw) = std::env::var("SKYDRIVE_FAKE_ACTIVE_WINDOW") {
            if let Ok(parsed) = serde_json::from_str::<ActiveWindowOut>(&raw) {
                return parsed;
            }
        }
        ActiveWindowOut::fake(4242, "fake.app", "Fake App", "Fake Window")
    }

    fn fixture_focused_window() -> Option<ActiveWindowOut> {
        std::env::var("SKYDRIVE_FAKE_FOCUSED_WINDOW")
            .ok()
            .and_then(|raw| serde_json::from_str::<ActiveWindowOut>(&raw).ok())
    }

    /// `SKYDRIVE_FAKE_WINDOWS` (JSON array, front-to-back) models an app with
    /// several windows; the first entry is frontmost until an activation
    /// overrides it.
    fn fixture_windows() -> Vec<ActiveWindowOut> {
        std::env::var("SKYDRIVE_FAKE_WINDOWS")
            .ok()
            .and_then(|raw| serde_json::from_str::<Vec<ActiveWindowOut>>(&raw).ok())
            .unwrap_or_default()
    }

    /// Active override (frontmost after `activate_app`), then fixture windows,
    /// deduplicated by window identity, falling back to the single default window.
    fn candidate_windows(&self) -> Vec<ActiveWindowOut> {
        let mut out: Vec<ActiveWindowOut> = Vec::new();
        let push = |out: &mut Vec<ActiveWindowOut>, w: ActiveWindowOut| {
            if let Some(id) = w.window_id {
                if out
                    .iter()
                    .any(|have| have.window_id == Some(id) && have.pid == w.pid && have.title == w.title)
                {
                    return;
                }
            }
            out.push(w);
        };
        if let Some(w) = self.active_window_override.lock().unwrap().clone() {
            push(&mut out, w);
        }
        for w in Self::fixture_windows() {
            push(&mut out, w);
        }
        if out.is_empty() {
            out.push(Self::fixture_active_window());
        }
        out
    }

    fn describe_candidates(windows: &[ActiveWindowOut]) -> String {
        if windows.is_empty() {
            return "<none>".into();
        }
        windows
            .iter()
            .map(|w| {
                format!(
                    "{:?} (window_id={})",
                    w.title.clone().unwrap_or_default(),
                    w.window_id
                        .map(|id| id.to_string())
                        .unwrap_or_else(|| "?".into())
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn drop_focused_elements(&self) -> bool {
        env_flag("SKYDRIVE_FAKE_NO_FOCUSED")
    }

    fn activate_for(
        &self,
        selector: &AppSelector,
        action: &str,
    ) -> Result<ActiveWindowOut, ApiError> {
        if selector.is_empty() {
            return Err(ApiError::bad_request(format!(
                "{action} needs app, bundle_id, name, path, or pid"
            )));
        }
        if env_flag("SKYDRIVE_FAKE_ACTIVATE_FAILS") {
            return Err(ApiError::new(
                ErrorCode::Timeout,
                format!("{action} failed: application did not come to the front"),
            ));
        }
        let candidates: Vec<ActiveWindowOut> = self
            .candidate_windows()
            .into_iter()
            .filter(|w| w.matches_app_selector(selector))
            .collect();
        let window = if selector.selects_window() {
            let matched: Vec<ActiveWindowOut> = candidates
                .iter()
                .filter(|w| w.matches_selector(selector))
                .cloned()
                .collect();
            match matched.len() {
                0 => {
                    return Err(ApiError::bad_request(format!(
                        "no window matches {} (windows: {})",
                        selector.describe(),
                        Self::describe_candidates(&candidates)
                    )));
                }
                _ => matched[0].clone(),
            }
        } else if let Some(first) = candidates.into_iter().next() {
            first
        } else {
            let bundle = selector
                .bundle_id
                .clone()
                .or_else(|| selector.app.clone())
                .or_else(|| selector.name.clone())
                .or_else(|| selector.path.clone());
            let name = selector
                .name
                .clone()
                .or_else(|| selector.app.clone())
                .or(bundle.clone());
            ActiveWindowOut {
                app: bundle,
                name,
                path: selector.path.clone(),
                pid: selector.pid.unwrap_or(4242),
                title: Some("Fake Window".into()),
                bounds: Some([0.0, 0.0, 800.0, 600.0]),
                layer: Some(0),
                window_id: Some(selector.pid.unwrap_or(4242) as u64),
                source: format!("fake-{action}"),
                mismatch: None,
            }
        };
        *self.active_window_override.lock().unwrap() = Some(window.clone());
        self.log(json!({"action": action, "selector": selector.describe(), "pid": window.pid}));
        Ok(window)
    }

    fn maybe_slow(&self) {
        if self.slow_ms > 0 {
            std::thread::sleep(std::time::Duration::from_millis(self.slow_ms));
        }
    }

    fn apply_overrides(&self, elements: Vec<RawElement>) -> Vec<RawElement> {
        let pressed = self.pressed.lock().unwrap().clone();
        let focused_override = *self.focused_override.lock().unwrap();
        elements
            .into_iter()
            .map(|mut e| {
                if pressed.contains(&e.handle) {
                    e.title.push_str(" [pressed]");
                }
                if let Some(h) = focused_override {
                    e.focused = h == e.handle;
                }
                if self.drop_focused_elements() {
                    e.focused = false;
                }
                e
            })
            .collect()
    }

    fn log(&self, entry: serde_json::Value) {
        if let Ok(path) = std::env::var("SKYDRIVE_FAKE_LOG") {
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
            {
                let _ = writeln!(file, "{entry}");
            }
        }
    }

    fn elements(&self) -> Vec<RawElement> {
        let path = match std::env::var("SKYDRIVE_FAKE_ELEMENTS") {
            Ok(p) => p,
            Err(_) => return self.apply_overrides(default_elements()),
        };
        let raw = match std::fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(_) => return self.apply_overrides(default_elements()),
        };
        let parsed: Vec<FakeElement> = serde_json::from_str(&raw).unwrap_or_default();
        let pressed = self.pressed.lock().unwrap().clone();
        let focused_override = *self.focused_override.lock().unwrap();
        parsed
            .into_iter()
            .enumerate()
            .map(|(i, e)| {
                let handle = (i + 1) as u64;
                let mut title = e.title;
                if pressed.contains(&handle) {
                    title.push_str(" [pressed]");
                }
                RawElement {
                    handle,
                    role: e.role,
                    title,
                    frame: e.frame,
                    enabled: e.enabled,
                    value: e.value,
                    secure: e.secure,
                    focused: if self.drop_focused_elements() {
                        false
                    } else {
                        match focused_override {
                            Some(h) => h == handle,
                            None => e.focused,
                        }
                    },
                }
            })
            .collect()
    }
}

fn default_elements() -> Vec<RawElement> {
    vec![
        RawElement {
            handle: 1,
            role: "AXWindow".into(),
            title: "Fixture".into(),
            frame: [0.0, 0.0, 800.0, 600.0],
            enabled: true,
            value: None,
            secure: false,
            focused: false,
        },
        RawElement {
            handle: 2,
            role: "AXButton".into(),
            title: "Search".into(),
            frame: [10.0, 20.0, 100.0, 30.0],
            enabled: true,
            value: None,
            secure: false,
            focused: false,
        },
        RawElement {
            handle: 3,
            role: "AXTextField".into(),
            title: "Query".into(),
            frame: [120.0, 20.0, 200.0, 30.0],
            enabled: true,
            value: Some(String::new()),
            secure: false,
            focused: true,
        },
    ]
}

impl Backend for FakeBackend {
    fn name(&self) -> &'static str {
        "fake"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            capture: !self.no_display,
            input: !self.no_display,
            semantics: !self.no_display,
            wayland: false,
        }
    }

    fn permissions(&self) -> Permissions {
        Permissions {
            screen_recording: !self.no_capture && !self.no_display,
            accessibility: !self.no_display,
        }
    }

    fn displays(&self) -> Result<Vec<DisplayInfo>, ApiError> {
        if self.no_display {
            return Ok(Vec::new());
        }
        if let Some(override_list) = self.displays_override.lock().unwrap().as_ref() {
            return Ok(override_list.clone());
        }
        Ok(vec![DisplayInfo {
            monitor_id: "fake-0".into(),
            display_id: "display-0".into(),
            width: 800,
            height: 600,
            scale: 1.0,
            origin_x: 0.0,
            origin_y: 0.0,
            primary: true,
        }])
    }

    fn capture(&self, display: &DisplayInfo, _exclude_windows: &[u64]) -> Result<Frame, ApiError> {
        if self.no_capture {
            return Err(ApiError::new(
                ErrorCode::CaptureDenied,
                "screen recording permission is not granted",
            ));
        }
        let (w, h) = (display.width, display.height);
        let count = if self.static_frames {
            0
        } else {
            self.action_counter.load(Ordering::SeqCst)
        };
        let mut rgba = vec![0u8; (w as usize) * (h as usize) * 4];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) as usize) * 4;
                rgba[i] = (x % 256) as u8;
                rgba[i + 1] = (y % 256) as u8;
                // The whole frame depends on the action counter so any ROI sees a change.
                rgba[i + 2] = ((x + y + count as u32) % 256) as u8;
                rgba[i + 3] = 255;
            }
        }
        // A blinking text cursor: toggles on every capture without an action,
        // as a 1px-wide dark bar over 12 rows.
        if self.blink_cursor && self.capture_calls.fetch_add(1, Ordering::SeqCst) % 2 == 0 {
            for y in 200..212u32.min(h) {
                if 60 < w {
                    let i = ((y * w + 60) as usize) * 4;
                    rgba[i] = 0;
                    rgba[i + 1] = 0;
                    rgba[i + 2] = 0;
                }
            }
        }
        Ok(Frame::from_vec(w, h, rgba))
    }

    fn active_window_elements(&self) -> Result<Vec<RawElement>, ApiError> {
        Ok(self.elements())
    }

    fn active_window(&self) -> Option<ActiveWindowOut> {
        if let Some(window) = self.active_window_override.lock().unwrap().clone() {
            return Some(window);
        }
        if let Some(first) = Self::fixture_windows().into_iter().next() {
            return Some(first);
        }
        Some(Self::fixture_active_window())
    }

    fn focused_window(&self) -> Option<ActiveWindowOut> {
        Self::fixture_focused_window().or_else(|| self.active_window())
    }

    fn focused_window_for(&self, app: Option<&AppSelector>) -> Option<ActiveWindowOut> {
        match app {
            Some(selector) => self
                .candidate_windows()
                .into_iter()
                .find(|w| w.matches_selector(selector)),
            None => self.focused_window(),
        }
    }

    fn active_window_elements_for(
        &self,
        app: Option<&AppSelector>,
    ) -> Result<Vec<RawElement>, ApiError> {
        if let Some(selector) = app {
            if selector.selects_window() {
                let matched: Vec<ActiveWindowOut> = self
                    .candidate_windows()
                    .into_iter()
                    .filter(|w| w.matches_selector(selector))
                    .collect();
                if matched.len() > 1 {
                    return Err(ApiError::bad_request(format!(
                        "window selector {} is ambiguous; matches: {}",
                        selector.describe(),
                        Self::describe_candidates(&matched)
                    )));
                }
            }
            match self.focused_window_for(Some(selector)) {
                Some(window) if window.matches_selector(selector) => {}
                Some(window) => {
                    return Err(ApiError::bad_request(format!(
                        "no window matches {} (active: app={:?} name={:?} title={:?} window_id={:?})",
                        selector.describe(),
                        window.app,
                        window.name,
                        window.title,
                        window.window_id
                    )));
                }
                None => {
                    return Err(ApiError::bad_request(format!(
                        "no window matches {} (windows: {})",
                        selector.describe(),
                        Self::describe_candidates(&self.candidate_windows())
                    )));
                }
            }
        }
        Ok(self.elements())
    }

    fn app_windows(&self, selector: &AppSelector) -> Vec<ActiveWindowOut> {
        let app_only = AppSelector {
            window_title: None,
            window_id: None,
            ..selector.clone()
        };
        self.candidate_windows()
            .into_iter()
            .filter(|w| w.matches_selector(&app_only))
            .collect()
    }

    fn window_at_point(&self, _gx: f64, _gy: f64) -> Option<ActiveWindowOut> {
        self.active_window()
    }

    fn invalidate_frame_cache(&self) {
        self.log(json!({"action": "invalidate_frame_cache"}));
    }

    fn activate_app(&self, selector: &AppSelector) -> Result<ActiveWindowOut, ApiError> {
        self.activate_for(selector, "activate_app")
    }

    fn open_app(&self, selector: &AppSelector) -> Result<ActiveWindowOut, ApiError> {
        self.activate_for(selector, "open_app")
    }

    fn recheck_element(&self, handle: u64) -> Option<RawElement> {
        self.elements().into_iter().find(|e| e.handle == handle)
    }

    fn pointer_position(&self) -> Option<(f64, f64)> {
        Some(*self.pointer.lock().unwrap())
    }

    fn move_pointer(&self, gx: f64, gy: f64) -> Result<(), ApiError> {
        self.maybe_slow();
        *self.pointer.lock().unwrap() = (gx, gy);
        self.log(json!({"action": "move", "x": gx, "y": gy}));
        Ok(())
    }

    fn click(&self, gx: f64, gy: f64, button: Button, count: u32) -> Result<(), ApiError> {
        self.maybe_slow();
        *self.pointer.lock().unwrap() = (gx, gy);
        self.action_counter.fetch_add(1, Ordering::SeqCst);
        self.log(json!({"action": "click", "x": gx, "y": gy, "button": button, "count": count}));
        Ok(())
    }

    fn drag(&self, from: (f64, f64), to: (f64, f64), button: Button) -> Result<(), ApiError> {
        *self.pointer.lock().unwrap() = to;
        self.action_counter.fetch_add(1, Ordering::SeqCst);
        self.log(json!({"action": "drag", "from": [from.0, from.1], "to": [to.0, to.1], "button": button}));
        Ok(())
    }

    fn scroll(&self, gx: f64, gy: f64, dx: i32, dy: i32) -> Result<(), ApiError> {
        *self.pointer.lock().unwrap() = (gx, gy);
        self.action_counter.fetch_add(1, Ordering::SeqCst);
        self.log(json!({"action": "scroll", "x": gx, "y": gy, "dx": dx, "dy": dy}));
        Ok(())
    }

    fn key(&self, chord: &Chord) -> Result<(), ApiError> {
        self.maybe_slow();
        self.action_counter.fetch_add(1, Ordering::SeqCst);
        self.log(json!({"action": "key", "key": chord.key, "modifiers": chord.modifiers.iter().map(|m| m.name()).collect::<Vec<_>>()}));
        Ok(())
    }

    fn key_down(&self, chord: &Chord) -> Result<(), ApiError> {
        self.action_counter.fetch_add(1, Ordering::SeqCst);
        self.log(json!({"action": "key_down", "key": chord.key}));
        Ok(())
    }

    fn key_up(&self, chord: &Chord) -> Result<(), ApiError> {
        self.log(json!({"action": "key_up", "key": chord.key}));
        Ok(())
    }

    fn type_text(&self, text: &str, delay_ms: u64) -> Result<(), ApiError> {
        self.maybe_slow();
        self.action_counter.fetch_add(1, Ordering::SeqCst);
        self.log(json!({"action": "type", "text": text, "delay_ms": delay_ms}));
        Ok(())
    }

    fn press_element(&self, handle: u64) -> Result<(), ApiError> {
        if self.recheck_element(handle).is_none() {
            return Err(ApiError::new(
                ErrorCode::ElementChanged,
                format!("element handle {handle} disappeared"),
            ));
        }
        self.action_counter.fetch_add(1, Ordering::SeqCst);
        self.pressed.lock().unwrap().insert(handle);
        self.log(json!({"action": "press", "handle": handle}));
        Ok(())
    }

    fn focus_element(&self, handle: u64) -> Result<(), ApiError> {
        if self.recheck_element(handle).is_none() {
            return Err(ApiError::new(
                ErrorCode::ElementChanged,
                format!("element handle {handle} disappeared"),
            ));
        }
        self.action_counter.fetch_add(1, Ordering::SeqCst);
        *self.focused_override.lock().unwrap() = Some(handle);
        self.log(json!({"action": "focus", "handle": handle}));
        Ok(())
    }
}
