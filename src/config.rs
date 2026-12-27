// 0BSD — see LICENSE.
//! §10 configuration — every field has a default; a missing file is valid.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::api::ApiError;
use crate::paths;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub ui: UiConfig,
    pub capture: CaptureConfig,
    pub input: InputConfig,
    pub runtime: RuntimeConfig,
    pub observe: ObserveConfig,
    pub record: RecordConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            ui: UiConfig::default(),
            capture: CaptureConfig::default(),
            input: InputConfig::default(),
            runtime: RuntimeConfig::default(),
            observe: ObserveConfig::default(),
            record: RecordConfig::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    pub hud: bool,
    pub hud_style: String,
    pub hud_anchor: String,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            hud: true,
            hud_style: "menu".into(),
            hud_anchor: "top-right".into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CaptureConfig {
    pub exclude_self: bool,
    pub exclude_apps: Vec<String>,
    /// Keep a `SCStream` running during capture bursts (fast warm captures) and stop
    /// it after an idle window; false falls back to per-call screenshots (lower RSS,
    /// slower warm captures).
    pub streaming: bool,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            exclude_self: true,
            exclude_apps: Vec::new(),
            streaming: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct InputConfig {
    pub type_delay_ms: u64,
}

impl Default for InputConfig {
    fn default() -> Self {
        Self::new()
    }
}

impl InputConfig {
    fn new() -> Self {
        Self { type_delay_ms: 0 }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RuntimeConfig {
    pub auto_start: bool,
    pub log: String,
    /// Persist the event ring to `<data>/events.jsonl` (no images, no typed text)
    /// so a stopped or failed run can still be inspected afterwards.
    pub events_log: bool,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            auto_start: true,
            log: "off".into(),
            events_log: true,
        }
    }
}

/// Defaults applied when `desktop_observe` / `skydrive observe` omit size/format.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ObserveConfig {
    /// Downscale cap `[width, height]`; `None` keeps the full monitor resolution.
    pub max_size: Option<[u32; 2]>,
    /// `png` (default) or `jpeg`.
    pub format: String,
}

impl Default for ObserveConfig {
    fn default() -> Self {
        Self {
            max_size: None,
            format: "png".into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RecordConfig {
    pub dir: Option<String>,
    pub enabled: bool,
    pub frames: bool,
    pub include_text: bool,
    pub max_bytes: u64,
}

impl Default for RecordConfig {
    fn default() -> Self {
        Self {
            dir: None,
            enabled: false,
            frames: true,
            include_text: false,
            max_bytes: 512_000_000,
        }
    }
}

impl RecordConfig {
    pub fn recordings_dir(&self) -> std::path::PathBuf {
        match &self.dir {
            Some(dir) => paths::expand_tilde(dir),
            None => paths::default_recordings_dir(),
        }
    }
}

impl Config {
    /// Load `SKYDRIVE_HOME/config.toml` (or the platform default path).
    pub fn load() -> Result<Self, ApiError> {
        let path = paths::config_path();
        if !path.exists() {
            return Ok(Self::default());
        }
        Self::from_path(&path)
    }

    pub fn from_path(path: &Path) -> Result<Self, ApiError> {
        let raw = std::fs::read_to_string(path).map_err(|e| {
            ApiError::bad_request(format!("cannot read config {}: {e}", path.display()))
        })?;
        Self::from_toml(&raw)
    }

    pub fn from_toml(raw: &str) -> Result<Self, ApiError> {
        toml::from_str(raw)
            .map_err(|e| ApiError::bad_request(format!("invalid skydrive config: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_spec() {
        let c = Config::default();
        assert!(c.ui.hud);
        assert_eq!(c.ui.hud_style, "menu");
        assert_eq!(c.ui.hud_anchor, "top-right");
        assert!(c.capture.exclude_self);
        assert!(c.capture.exclude_apps.is_empty());
        assert!(c.capture.streaming);
        assert_eq!(c.input.type_delay_ms, 0);
        assert!(c.runtime.auto_start);
        assert_eq!(c.runtime.log, "off");
        assert!(c.runtime.events_log);
        assert_eq!(c.observe.max_size, None);
        assert_eq!(c.observe.format, "png");
        assert!(!c.record.enabled);
        assert!(c.record.frames);
        assert!(!c.record.include_text);
        assert_eq!(c.record.max_bytes, 512_000_000);
    }

    #[test]
    fn empty_document_is_valid() {
        let c = Config::from_toml("").unwrap();
        assert_eq!(c, Config::default());
    }

    #[test]
    fn partial_document_keeps_other_defaults() {
        let c = Config::from_toml("[capture]\nstreaming = false\n").unwrap();
        assert!(!c.capture.streaming);
        assert!(c.capture.exclude_self);
        let c = Config::from_toml("[record]\nenabled = true\n").unwrap();
        assert!(c.record.enabled);
        assert!(c.record.frames);
        assert!(c.ui.hud);
    }

    #[test]
    fn full_document_roundtrips() {
        let raw = r#"
[ui]
hud = false
hud_style = "off"
hud_anchor = "top-left"

[capture]
exclude_self = true
exclude_apps = ["com.1password.1password"]
streaming = false

[input]
type_delay_ms = 12

[runtime]
auto_start = false
log = "stderr"
events_log = false

[observe]
max_size = [1280, 800]
format = "jpeg"

[record]
dir = "/tmp/rec"
enabled = true
frames = false
include_text = true
max_bytes = 1000
"#;
        let c = Config::from_toml(raw).unwrap();
        assert!(!c.ui.hud);
        assert_eq!(c.capture.exclude_apps, vec!["com.1password.1password"]);
        assert!(!c.capture.streaming);
        assert_eq!(c.input.type_delay_ms, 12);
        assert!(!c.runtime.auto_start);
        assert!(!c.runtime.events_log);
        assert_eq!(c.observe.max_size, Some([1280, 800]));
        assert_eq!(c.observe.format, "jpeg");
        assert_eq!(c.record.dir.as_deref(), Some("/tmp/rec"));
        assert!(c.record.include_text);
    }

    #[test]
    fn invalid_toml_is_bad_request() {
        let err = Config::from_toml("not toml = = =").unwrap_err();
        assert_eq!(err.code, crate::api::ErrorCode::BadRequest);
    }
}
