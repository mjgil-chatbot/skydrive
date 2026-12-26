// 0BSD — see LICENSE.
//! Platform backends: capture, input, semantics behind one trait.

use std::sync::Arc;

use crate::api::{ApiError, Button, Capabilities, DisplayOut};
use crate::keys::Chord;

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "linux")]
pub mod linux_atspi;
#[cfg(target_os = "macos")]
pub mod macos;

pub mod fake;

#[derive(Debug, Clone, PartialEq)]
pub struct DisplayInfo {
    pub monitor_id: String,
    pub display_id: String,
    /// Screenshot pixel width of the monitor image.
    pub width: u32,
    pub height: u32,
    /// pixels per display point (2.0 on Retina).
    pub scale: f64,
    /// Display origin in global display points (CG coordinates on macOS, root coords on X11).
    pub origin_x: f64,
    pub origin_y: f64,
    pub primary: bool,
}

impl DisplayInfo {
    pub fn out(&self) -> DisplayOut {
        DisplayOut {
            monitor_id: self.monitor_id.clone(),
            width: self.width,
            height: self.height,
            scale: self.scale,
            origin_x: self.origin_x,
            origin_y: self.origin_y,
            primary: self.primary,
        }
    }
}

/// RGBA8 pixels, top-left origin. `rgba` is shared (`Arc`) so the streaming
/// capture path can hand out frames without copying ~22 MB per observe.
#[derive(Debug, Clone)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub rgba: Arc<Vec<u8>>,
}

impl Frame {
    pub fn from_vec(width: u32, height: u32, rgba: Vec<u8>) -> Self {
        Self {
            width,
            height,
            rgba: Arc::new(rgba),
        }
    }

    pub fn from_shared(width: u32, height: u32, rgba: Arc<Vec<u8>>) -> Self {
        Self {
            width,
            height,
            rgba,
        }
    }

    pub fn rgba_slice(&self) -> &[u8] {
        self.rgba.as_slice()
    }
}

#[derive(Debug, Clone)]
pub struct RawElement {
    /// Opaque backend handle used to re-check / press / focus the element.
    pub handle: u64,
    pub role: String,
    pub title: String,
    /// Global display points: x, y, w, h.
    pub frame: [f64; 4],
    pub enabled: bool,
    pub value: Option<String>,
    pub secure: bool,
    pub focused: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Permissions {
    pub screen_recording: bool,
    pub accessibility: bool,
}

pub trait Backend: Send {
    /// Optional configuration hook (capture exclusions, HUD).
    fn configure(&mut self, _cfg: &crate::config::Config) {}
    fn name(&self) -> &'static str;
    fn capabilities(&self) -> Capabilities;
    fn permissions(&self) -> Permissions;
    /// Trigger the OS permission prompts (macOS: adds the daemon to the System
    /// Settings lists for Screen Recording and Accessibility). Never blocks.
    fn request_permissions(&self) -> Permissions {
        self.permissions()
    }
    fn displays(&self) -> Result<Vec<DisplayInfo>, ApiError>;
    fn capture(&self, display: &DisplayInfo, exclude_windows: &[u64]) -> Result<Frame, ApiError>;
    /// Elements of the active window, top-level walk order.
    fn active_window_elements(&self) -> Result<Vec<RawElement>, ApiError>;
    /// Re-read an element's role/frame; None when it disappeared.
    fn recheck_element(&self, handle: u64) -> Option<RawElement>;
    /// Pointer position in global display points.
    fn pointer_position(&self) -> Option<(f64, f64)>;
    fn move_pointer(&self, gx: f64, gy: f64) -> Result<(), ApiError>;
    fn click(&self, gx: f64, gy: f64, button: Button, count: u32) -> Result<(), ApiError>;
    fn drag(&self, from: (f64, f64), to: (f64, f64), button: Button) -> Result<(), ApiError>;
    fn scroll(&self, gx: f64, gy: f64, dx: i32, dy: i32) -> Result<(), ApiError>;
    fn key(&self, chord: &Chord) -> Result<(), ApiError>;
    fn key_down(&self, chord: &Chord) -> Result<(), ApiError>;
    fn key_up(&self, chord: &Chord) -> Result<(), ApiError>;
    fn type_text(&self, text: &str, delay_ms: u64) -> Result<(), ApiError>;
    fn press_element(&self, handle: u64) -> Result<(), ApiError>;
    fn focus_element(&self, handle: u64) -> Result<(), ApiError>;
    /// Window ids owned by skydrive (the HUD) to exclude from captures.
    fn hud_windows(&self) -> Vec<u64> {
        Vec::new()
    }
}

/// Build the backend for this platform. `SKYDRIVE_BACKEND=fake` selects the test backend.
pub fn default_backend() -> Box<dyn Backend> {
    if std::env::var("SKYDRIVE_BACKEND").as_deref() == Ok("fake") {
        return Box::new(fake::FakeBackend::from_env());
    }
    #[cfg(target_os = "macos")]
    {
        Box::new(macos::MacBackend::new())
    }
    #[cfg(target_os = "linux")]
    {
        Box::new(linux::LinuxBackend::new())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        Box::new(fake::FakeBackend::from_env())
    }
}
