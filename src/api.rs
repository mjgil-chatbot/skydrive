// 0BSD — see LICENSE. Personal desktop eyes & hands for rust-chatbot.
//! Wire types shared by the daemon, the CLI, the MCP bridge and the recorder.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub const TOOL_OBSERVE: &str = "desktop_observe";
pub const TOOL_ACT: &str = "desktop_act";
pub const TOOL_SESSION_STATUS: &str = "session_status";
pub const TOOL_SESSION_STOP: &str = "session_stop";
pub const TOOL_SESSION_RESUME: &str = "session_resume";
pub const TOOL_OVERLAY_ANNOTATE: &str = "overlay_annotate";
pub const TOOL_RECORD_START: &str = "record_start";
pub const TOOL_RECORD_STOP: &str = "record_stop";

/// The eight tool names exposed over MCP, in display order.
pub const MCP_TOOLS: [&str; 8] = [
    TOOL_OBSERVE,
    TOOL_ACT,
    TOOL_SESSION_STATUS,
    TOOL_SESSION_STOP,
    TOOL_SESSION_RESUME,
    TOOL_OVERLAY_ANNOTATE,
    TOOL_RECORD_START,
    TOOL_RECORD_STOP,
];

/// Internal daemon operations used by the CLI (never exposed over MCP).
pub const OP_PING: &str = "__ping";
pub const OP_STOP_FINAL: &str = "__stop_final";
pub const OP_EVENTS: &str = "__events";
pub const OP_RECORD_STATUS: &str = "__record_status";
pub const OP_DOCTOR: &str = "__doctor";
pub const OP_REQUEST_PERMISSIONS: &str = "__request_permissions";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ApiError {
    pub code: ErrorCode,
    pub message: String,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code.as_str(), self.message)
    }
}

impl std::error::Error for ApiError {}

impl ApiError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::BadRequest, message)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    NoDisplay,
    CaptureDenied,
    AccessibilityDenied,
    InputUnavailable,
    ElementChanged,
    WindowMismatch,
    Timeout,
    DaemonUnavailable,
    BadRequest,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    #[serde(default)]
    pub id: Option<u64>,
    pub tool: String,
    #[serde(default)]
    pub args: Value,
}

impl Request {
    pub fn new(tool: impl Into<String>, args: Value) -> Self {
        Self {
            id: None,
            tool: tool.into(),
            args,
        }
    }
}

/// One-line reply envelope: `{"ok":true, ...fields}`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Reply {
    pub ok: bool,
    #[serde(flatten)]
    pub body: Map<String, Value>,
}

impl Reply {
    pub fn ok<T: Serialize>(value: T) -> Self {
        match serde_json::to_value(value) {
            Ok(Value::Object(mut map)) => {
                map.insert("ok".into(), Value::Bool(true));
                Self {
                    ok: true,
                    body: map,
                }
            }
            Ok(other) => {
                let mut map = Map::new();
                map.insert("value".into(), other);
                Self {
                    ok: true,
                    body: map,
                }
            }
            Err(e) => Self::err(ApiError::bad_request(format!(
                "reply serialization failed: {e}"
            ))),
        }
    }

    /// Build an ok reply from an already-owned JSON object map (no value clone).
    pub fn ok_map(mut map: Map<String, Value>) -> Self {
        map.insert("ok".into(), Value::Bool(true));
        Self {
            ok: true,
            body: map,
        }
    }

    pub fn err(error: ApiError) -> Self {
        let mut body = Map::new();
        body.insert("error".into(), serde_json::to_value(&error).unwrap());
        Self { ok: false, body }
    }

    pub fn from_value(v: Value) -> Self {
        match v {
            Value::Object(map) => {
                let ok = map.get("ok").and_then(Value::as_bool).unwrap_or(false);
                Self { ok, body: map }
            }
            other => {
                let mut map = Map::new();
                map.insert("value".into(), other);
                Self {
                    ok: false,
                    body: map,
                }
            }
        }
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        self.body.get(key)
    }

    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| Value::Null)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Space {
    Px,
    Norm,
}

impl Default for Space {
    fn default() -> Self {
        Space::Px
    }
}

/// A point target: a normalized/pixel coordinate or an element ref.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum PointSpec {
    Ref {
        #[serde(rename = "ref")]
        reference: String,
    },
    Coord {
        x: f64,
        y: f64,
        #[serde(default)]
        space: Space,
    },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Button {
    #[default]
    Left,
    Right,
    Middle,
}

fn default_one() -> u32 {
    1
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Move {
        target: PointSpec,
    },
    Click {
        target: PointSpec,
        #[serde(default)]
        button: Button,
        #[serde(default = "default_one")]
        count: u32,
    },
    Drag {
        from: PointSpec,
        to: PointSpec,
        #[serde(default)]
        button: Button,
    },
    Scroll {
        target: PointSpec,
        #[serde(default)]
        dx: i32,
        #[serde(default)]
        dy: i32,
    },
    Key {
        chord: Vec<String>,
    },
    Hold {
        chord: Vec<String>,
        duration_ms: u64,
    },
    Release {
        chord: Vec<String>,
    },
    Type {
        text: String,
        #[serde(default)]
        delay_ms: Option<u64>,
    },
    Focus {
        #[serde(rename = "ref")]
        reference: String,
    },
    Press {
        #[serde(rename = "ref")]
        reference: String,
    },
    /// Bring a running application (and optionally its window) to the front.
    ActivateApp {
        #[serde(default)]
        app: Option<String>,
        #[serde(default)]
        bundle_id: Option<String>,
        #[serde(default)]
        name: Option<String>,
        /// Filesystem path to the `.app` bundle (e.g. `/Applications/Terminal.app`).
        #[serde(default)]
        path: Option<String>,
        #[serde(default)]
        pid: Option<u32>,
        /// Select a specific window of the application (case-insensitive
        /// substring of its title). Required to disambiguate when the app has
        /// several windows.
        #[serde(default)]
        window_title: Option<String>,
        /// Select a specific window of the application by platform window id.
        #[serde(default)]
        window_id: Option<u64>,
    },
    /// Launch an application if needed and bring it to the front.
    OpenApp {
        #[serde(default)]
        app: Option<String>,
        #[serde(default)]
        bundle_id: Option<String>,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        path: Option<String>,
        #[serde(default)]
        pid: Option<u32>,
        /// Select a specific window of the application (case-insensitive
        /// substring of its title).
        #[serde(default)]
        window_title: Option<String>,
        /// Select a specific window of the application by platform window id.
        #[serde(default)]
        window_id: Option<u64>,
    },
    /// Sleep inside an action batch (bounded by the per-step limit).
    Wait {
        ms: u64,
    },
}

/// Identifies an application: bundle id (macOS), or name/app/path/pid.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AppSelector {
    #[serde(default)]
    pub app: Option<String>,
    #[serde(default)]
    pub bundle_id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    /// Path of the application bundle (macOS: `/Applications/Terminal.app`).
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub pid: Option<u32>,
    /// Select one window of the application: case-insensitive substring of
    /// its title. `None` selects the app's focused/main window.
    #[serde(default)]
    pub window_title: Option<String>,
    /// Select one window of the application by platform window id
    /// (CGWindowID on macOS, X11 window id on Linux).
    #[serde(default)]
    pub window_id: Option<u64>,
}

impl AppSelector {
    pub fn new(
        app: Option<String>,
        bundle_id: Option<String>,
        name: Option<String>,
        path: Option<String>,
        pid: Option<u32>,
    ) -> Self {
        Self {
            app,
            bundle_id,
            name,
            path,
            pid,
            window_title: None,
            window_id: None,
        }
    }

    /// Return this selector with an explicit window filter attached.
    pub fn with_window(
        mut self,
        window_title: Option<String>,
        window_id: Option<u64>,
    ) -> Self {
        self.window_title = window_title;
        self.window_id = window_id;
        self
    }

    /// True when the selector narrows the target to one specific window.
    pub fn selects_window(&self) -> bool {
        self.window_id.is_some()
            || self
                .window_title
                .as_deref()
                .is_some_and(|t| !t.trim().is_empty())
    }

    /// Classify a single app string (the request-level `app` field and
    /// `observe --app`): a filesystem path → `path`, a dotted identifier →
    /// `bundle_id`, anything else → `app` (name matching).
    pub fn from_app_string(value: &str) -> Self {
        let v = value.trim();
        let looks_like_path = v.starts_with('/')
            || v.starts_with('~')
            || v.contains('/')
            || v.to_ascii_lowercase().ends_with(".app");
        if looks_like_path {
            Self {
                path: Some(v.to_string()),
                ..Self::default()
            }
        } else if v.contains('.') {
            Self {
                bundle_id: Some(v.to_string()),
                ..Self::default()
            }
        } else {
            Self {
                app: Some(v.to_string()),
                ..Self::default()
            }
        }
    }

    pub fn describe(&self) -> String {
        let base = if let Some(pid) = self.pid {
            format!("pid={pid}")
        } else if let Some(bundle) = &self.bundle_id {
            format!("bundle_id={bundle}")
        } else if let Some(path) = &self.path {
            format!("path={path}")
        } else if let Some(name) = &self.name {
            format!("name={name}")
        } else if let Some(app) = &self.app {
            format!("app={app}")
        } else {
            "<empty>".into()
        };
        let mut out = base;
        if let Some(title) = self
            .window_title
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
        {
            out.push_str(&format!(" window_title={title:?}"));
        }
        if let Some(id) = self.window_id {
            out.push_str(&format!(" window_id={id}"));
        }
        out
    }

    /// True when a selector was given at all.
    pub fn is_empty(&self) -> bool {
        self.app.as_deref().is_none_or(|v| v.trim().is_empty())
            && self.bundle_id.as_ref().is_none_or(|v| v.trim().is_empty())
            && self.name.as_deref().is_none_or(|v| v.trim().is_empty())
            && self.path.as_deref().is_none_or(|v| v.trim().is_empty())
            && self.pid.is_none()
    }
}

impl Action {
    pub fn kind(&self) -> &'static str {
        match self {
            Action::Move { .. } => "move",
            Action::Click { .. } => "click",
            Action::Drag { .. } => "drag",
            Action::Scroll { .. } => "scroll",
            Action::Key { .. } => "key",
            Action::Hold { .. } => "hold",
            Action::Release { .. } => "release",
            Action::Type { .. } => "type",
            Action::Focus { .. } => "focus",
            Action::Press { .. } => "press",
            Action::ActivateApp { .. } => "activate_app",
            Action::OpenApp { .. } => "open_app",
            Action::Wait { .. } => "wait",
        }
    }
}

impl Action {
    pub fn selector(&self) -> Option<AppSelector> {
        match self {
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
            } => Some(
                AppSelector::new(
                    app.clone(),
                    bundle_id.clone(),
                    name.clone(),
                    path.clone(),
                    *pid,
                )
                .with_window(window_title.clone(), *window_id),
            ),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct Roi {
    pub x: i64,
    pub y: i64,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ObserveArgs {
    #[serde(default)]
    pub monitor_id: Option<String>,
    #[serde(default)]
    pub roi: Option<Roi>,
    #[serde(default = "default_true")]
    pub include_image: bool,
    #[serde(default = "default_true")]
    pub include_semantics: bool,
    #[serde(default)]
    pub max_size: Option<[u32; 2]>,
    /// Image format; `None` uses `[observe] format` from config (default png).
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default)]
    pub text_limit: Option<u32>,
    /// Walk this application's focused/main window instead of the ambient frontmost one.
    #[serde(default)]
    pub app: Option<String>,
    /// With `app`: select a specific window by title substring (case-insensitive).
    #[serde(default)]
    pub window_title: Option<String>,
    /// With `app`: select a specific window by platform window id.
    #[serde(default)]
    pub window_id: Option<u64>,
    /// Run on-device OCR (macOS Vision) on the captured frame and return the
    /// recognized lines in `ocr`.
    #[serde(default)]
    pub ocr: bool,
    /// OCR recognition level: `accurate` (default) or `fast`.
    #[serde(default)]
    pub ocr_level: Option<String>,
    /// Image delivery mode: `always` (default) or `changed` (omit `image_b64`
    /// and report `image_unchanged: true` when the frame is identical to the
    /// previous observation of the same view).
    #[serde(default)]
    pub image: Option<String>,
    /// With `app`: crop the returned image to the selected window's bounds
    /// (reported in `image.roi_origin`). Cannot be combined with `roi`.
    #[serde(default)]
    pub crop_to_window: bool,
}

impl Default for ObserveArgs {
    fn default() -> Self {
        Self {
            monitor_id: None,
            roi: None,
            include_image: true,
            include_semantics: true,
            max_size: None,
            format: None,
            text_limit: None,
            app: None,
            window_title: None,
            window_id: None,
            ocr: false,
            ocr_level: None,
            image: None,
            crop_to_window: false,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ActArgs {
    #[serde(default)]
    pub action: Option<Action>,
    #[serde(default)]
    pub update: Option<Vec<Action>>,
    #[serde(default)]
    pub monitor_id: Option<String>,
    #[serde(default)]
    pub return_observation: bool,
    #[serde(default = "default_true")]
    pub verify: bool,
    #[serde(default)]
    pub stop_on_error: bool,
    /// Activate this application before running the steps (bundle id and/or name).
    #[serde(default)]
    pub app: Option<String>,
    /// With `app`: activate/select this specific window of the application.
    #[serde(default)]
    pub window_title: Option<String>,
    /// With `app`: select this specific window by platform window id.
    #[serde(default)]
    pub window_id: Option<u64>,
    /// Plan and validate every step without activating apps, injecting input or
    /// verifying (no screen change). The reply carries `dry_run: true` and each
    /// result carries a `plan` object.
    #[serde(default)]
    pub dry_run: bool,
    /// Wait this long before the post-action observation (default 120 ms).
    #[serde(default)]
    pub settle_ms: Option<u64>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct SessionStopArgs {
    #[serde(default)]
    pub scope: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct OverlayArgs {
    #[serde(default)]
    pub monitor_id: Option<String>,
    #[serde(default)]
    pub shapes: Vec<Value>,
    #[serde(default)]
    pub hover_to_clear: Option<bool>,
    #[serde(default)]
    pub auto_clear_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FactKind {
    Start,
    StopFinal,
    RecordStart,
    RecordStop,
    Observe,
    Act,
    ActResult,
    Degraded,
}

/// One event ring / recording entry (JSONL line).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionFact {
    pub seq: u64,
    pub ts: String,
    pub kind: FactKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub landed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recording_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<Value>,
}

pub fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageMeta {
    pub width: u32,
    pub height: u32,
    pub scale: f64,
    pub origin_x: f64,
    pub origin_y: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roi_origin: Option<[i64; 2]>,
    /// Monitor-space size of the delivered image before a `max_size` downscale.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_height: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ElementOut {
    #[serde(rename = "ref")]
    pub reference: String,
    pub role: String,
    pub title: String,
    pub frame: [f64; 4],
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secure: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FocusedOut {
    #[serde(rename = "ref")]
    pub reference: String,
    pub role: String,
    pub value: String,
    pub secure: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepResult {
    pub step: usize,
    pub landed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ApiError>,
    /// Wall time spent executing this step, including its verify window.
    #[serde(default)]
    pub elapsed_ms: u64,
    /// Dry-run only: what the step would do after resolving refs/coords/guards.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<Value>,
    /// Phase timings (resolve / dispatch / verify).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timings_ms: Option<StepTimings>,
}

/// Per-step phase timings (wall-clock milliseconds). `resolve` covers target,
/// ref and guard resolution; `dispatch` the input/backend call; `verify` the
/// post-action landed check.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct StepTimings {
    #[serde(default)]
    pub resolve_ms: u64,
    #[serde(default)]
    pub dispatch_ms: u64,
    #[serde(default)]
    pub verify_ms: u64,
}

/// Per-phase timings for one observation. Phases that did not run are omitted.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ObserveTimings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semantics_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encode_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ocr_ms: Option<u64>,
}

/// One OCR text line. `bbox` is `[x, y, width, height]` normalized to the
/// observation image (origin top-left).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OcrLine {
    pub text: String,
    pub confidence: f32,
    pub bbox: [f32; 4],
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OcrOut {
    pub lines: Vec<OcrLine>,
    pub elapsed_ms: u64,
    /// `accurate` or `fast`.
    pub level: String,
}

/// The frontmost application window, reported with every observation and act reply.
/// See SPEC §6.1; `source` records how it was resolved (`cg`, `ax`, `workspace`, `fake`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ActiveWindowOut {
    /// Bundle identifier on macOS (`com.brave.Browser`); WM_CLASS/executable on X11.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    /// Localized application name (`Brave Browser`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Path of the application bundle on disk (`/Applications/Terminal.app`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub pid: u32,
    /// Window title (best effort; absent for untitled windows).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Global display points `[x, y, width, height]`, top-left origin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bounds: Option<[f64; 4]>,
    /// Window layer (0 = normal app window).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layer: Option<i64>,
    /// Platform window identity: CGWindowID on macOS, X11 window id on Linux.
    /// Lets a caller verify that input will land in the window it selected
    /// when an application has several windows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_id: Option<u64>,
    /// How the window was resolved: `cg` | `ax` | `workspace` | `fake`.
    pub source: String,
    /// Set when AX / NSWorkspace / CGWindowList disagreed about the frontmost app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mismatch: Option<String>,
}

impl ActiveWindowOut {
    pub fn fake(pid: u32, app: &str, name: &str, title: &str) -> Self {
        Self {
            app: Some(app.into()),
            name: Some(name.into()),
            path: None,
            pid,
            title: Some(title.into()),
            bounds: Some([0.0, 0.0, 800.0, 600.0]),
            layer: Some(0),
            window_id: Some(pid as u64),
            source: "fake".into(),
            mismatch: None,
        }
    }

    /// True when this window belongs to the selector's application and, when
    /// the selector names a window (`window_title` / `window_id`), is that
    /// exact window.
    pub fn matches_selector(&self, selector: &AppSelector) -> bool {
        if !self.matches_app_selector(selector) {
            return false;
        }
        if let Some(id) = selector.window_id {
            if self.window_id != Some(id) {
                return false;
            }
        }
        if let Some(want) = selector
            .window_title
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
        {
            match &self.title {
                Some(have)
                    if have
                        .to_ascii_lowercase()
                        .contains(&want.to_ascii_lowercase()) => {}
                _ => return false,
            }
        }
        true
    }

    /// True when this window belongs to the selector's application (ignoring
    /// any `window_title` / `window_id` window filter).
    pub fn matches_app_selector(&self, selector: &AppSelector) -> bool {
        if let Some(pid) = selector.pid {
            return self.pid == pid;
        }
        let mut wanted: Vec<&str> = Vec::new();
        for value in [
            selector.bundle_id.as_deref(),
            selector.path.as_deref(),
            selector.app.as_deref(),
            selector.name.as_deref(),
        ] {
            if let Some(v) = value.map(str::trim).filter(|v| !v.is_empty()) {
                wanted.push(v);
            }
        }
        if wanted.is_empty() {
            return false;
        }
        let candidates: Vec<&str> = [
            self.app.as_deref(),
            self.name.as_deref(),
            self.path.as_deref(),
        ]
        .into_iter()
        .flatten()
        .filter(|v| !v.is_empty())
        .collect();
        wanted.iter().any(|want| {
            candidates.iter().any(|have| {
                have.eq_ignore_ascii_case(want)
                    || (want.len() >= 3
                        && have
                            .to_ascii_lowercase()
                            .contains(&want.to_ascii_lowercase()))
            })
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Capabilities {
    pub capture: bool,
    pub input: bool,
    pub semantics: bool,
    pub wayland: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DisplayOut {
    pub monitor_id: String,
    pub width: u32,
    pub height: u32,
    pub scale: f64,
    pub origin_x: f64,
    pub origin_y: f64,
    pub primary: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_selector_matches_only_its_window() {
        let mut win = ActiveWindowOut::fake(
            912,
            "com.brave.Browser",
            "Brave Browser",
            "GitHub - Brave (Private)",
        );
        win.window_id = Some(11);
        let app = AppSelector::from_app_string("com.brave.Browser");
        assert!(win.matches_selector(&app));
        let by_title = app.clone().with_window(Some("private".into()), None);
        assert!(win.matches_selector(&by_title));
        let wrong_title = app.clone().with_window(Some("Normal".into()), None);
        assert!(!win.matches_selector(&wrong_title));
        let by_id = app.clone().with_window(None, Some(11));
        assert!(win.matches_selector(&by_id));
        let wrong_id = app.clone().with_window(None, Some(10));
        assert!(!win.matches_selector(&wrong_id));
        let mut other = win.clone();
        other.window_id = Some(10);
        other.title = Some("GitHub".into());
        assert!(!other.matches_selector(&by_title));
        assert!(other.matches_app_selector(&app));
        assert!(other.matches_selector(&app));
        let selector = app.clone().with_window(Some("Private".into()), None);
        assert!(selector.describe().contains("window_title"));
        assert!(selector.selects_window());
        assert!(!AppSelector::from_app_string("Brave").selects_window());
    }

    #[test]
    fn window_mismatch_error_code_serializes() {
        let value = serde_json::to_value(ErrorCode::WindowMismatch).unwrap();
        assert_eq!(value, Value::String("window_mismatch".into()));
    }

    #[test]
    fn ok_map_marks_ok_and_keeps_fields() {
        let mut map = Map::new();
        map.insert("monitor_id".into(), Value::String("m1".into()));
        let reply = Reply::ok_map(map);
        assert!(reply.ok);
        assert_eq!(reply.get("monitor_id"), Some(&Value::String("m1".into())));
        let value = reply.to_value();
        assert_eq!(value["ok"], Value::Bool(true));
        assert_eq!(value["monitor_id"], Value::String("m1".into()));
    }

    #[test]
    fn error_reply_has_error_object_and_ok_false() {
        let reply = Reply::err(ApiError::bad_request("nope"));
        assert!(!reply.ok);
        let value = reply.to_value();
        assert_eq!(value["ok"], Value::Bool(false));
        assert_eq!(value["error"]["code"], Value::String("bad_request".into()));
    }

    #[test]
    fn app_actions_parse_and_report_selector() {
        let activate: Action = serde_json::from_value(
            serde_json::json!({"activate_app": {"bundle_id": "com.brave.Browser"}}),
        )
        .unwrap();
        assert_eq!(activate.kind(), "activate_app");
        let selector = activate.selector().unwrap();
        assert_eq!(selector.bundle_id.as_deref(), Some("com.brave.Browser"));
        assert!(selector.app.is_none());

        let open: Action =
            serde_json::from_value(serde_json::json!({"open_app": {"name": "Brave Browser"}}))
                .unwrap();
        assert_eq!(open.kind(), "open_app");
        assert_eq!(
            open.selector().unwrap().name.as_deref(),
            Some("Brave Browser")
        );

        let wait: Action = serde_json::from_value(serde_json::json!({"wait": {"ms": 40}})).unwrap();
        assert_eq!(wait.kind(), "wait");
        assert!(wait.selector().is_none());
    }

    #[test]
    fn app_actions_parse_path_selector() {
        let open: Action = serde_json::from_value(
            serde_json::json!({"open_app": {"path": "/Applications/Terminal.app"}}),
        )
        .unwrap();
        let selector = open.selector().unwrap();
        assert_eq!(selector.path.as_deref(), Some("/Applications/Terminal.app"));
        assert_eq!(selector.describe(), "path=/Applications/Terminal.app");
        assert!(!selector.is_empty());

        let activate: Action = serde_json::from_value(
            serde_json::json!({"activate_app": {"path": "/Applications/Terminal.app"}}),
        )
        .unwrap();
        assert_eq!(
            activate.selector().unwrap().path.as_deref(),
            Some("/Applications/Terminal.app")
        );
    }

    #[test]
    fn app_string_classification_prefers_path_then_bundle_id() {
        let by_path = AppSelector::from_app_string("/Applications/Terminal.app");
        assert_eq!(by_path.path.as_deref(), Some("/Applications/Terminal.app"));
        assert!(by_path.bundle_id.is_none() && by_path.app.is_none());

        let by_bundle = AppSelector::from_app_string("com.mjgil.terminal");
        assert_eq!(by_bundle.bundle_id.as_deref(), Some("com.mjgil.terminal"));
        assert!(by_bundle.path.is_none());

        let by_name = AppSelector::from_app_string("Terminal");
        assert_eq!(by_name.app.as_deref(), Some("Terminal"));
        assert!(by_name.path.is_none() && by_name.bundle_id.is_none());
    }

    #[test]
    fn active_window_matches_selectors() {
        let window = ActiveWindowOut::fake(912, "com.brave.Browser", "Brave Browser", "Home / X");
        let bundle = AppSelector {
            bundle_id: Some("COM.BRAVE.BROWSER".into()),
            ..AppSelector::default()
        };
        assert!(window.matches_selector(&bundle));
        let by_name = AppSelector {
            name: Some("brave".into()),
            ..AppSelector::default()
        };
        assert!(window.matches_selector(&by_name));
        let by_pid = AppSelector {
            pid: Some(912),
            ..AppSelector::default()
        };
        assert!(window.matches_selector(&by_pid));
        let wrong = AppSelector {
            app: Some("com.apple.Safari".into()),
            ..AppSelector::default()
        };
        assert!(!window.matches_selector(&wrong));
        assert!(!window.matches_selector(&AppSelector::default()));

        let mut with_path = window.clone();
        with_path.path = Some("/Applications/Brave Browser.app".into());
        let by_path = AppSelector {
            path: Some("/Applications/Brave Browser.app".into()),
            ..AppSelector::default()
        };
        assert!(with_path.matches_selector(&by_path));
        assert!(!window.matches_selector(&by_path));
    }
}
