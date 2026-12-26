// 0BSD — see LICENSE.
//! Tiny status HUD + click-through annotation overlay. On macOS both windows are
//! created and pumped on the process main thread (AppKit requirement); a cross-thread
//! slot carries status text and overlay shapes. HUD loss is never fatal.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde_json::Value;

use crate::config::UiConfig;

/// A drawn hint, in global display points (top-left origin, y down).
#[derive(Debug, Clone, PartialEq)]
pub enum OverlayShape {
    Circle { x: f64, y: f64, r: f64 },
    Box { x: f64, y: f64, w: f64, h: f64 },
    Arrow { from: (f64, f64), to: (f64, f64) },
}

impl OverlayShape {
    /// Axis-aligned bounding box (x, y, w, h) in global display points.
    pub fn bounds(&self) -> (f64, f64, f64, f64) {
        match self {
            OverlayShape::Circle { x, y, r } => (x - r, y - r, 2.0 * r, 2.0 * r),
            OverlayShape::Box { x, y, w, h } => (*x, *y, *w, *h),
            OverlayShape::Arrow { from, to } => {
                let min_x = from.0.min(to.0);
                let min_y = from.1.min(to.1);
                (min_x, min_y, (from.0 - to.0).abs(), (from.1 - to.1).abs())
            }
        }
    }

    pub fn contains(&self, x: f64, y: f64) -> bool {
        let (bx, by, bw, bh) = self.bounds();
        let pad = 6.0;
        x >= bx - pad && x <= bx + bw + pad && y >= by - pad && y <= by + bh + pad
    }
}

#[derive(Debug, Clone)]
pub struct OverlayState {
    pub shapes: Vec<OverlayShape>,
    pub hover_to_clear: bool,
    pub auto_clear_at: Option<Instant>,
    pub version: u64,
    pub origin_x: f64,
    pub origin_y: f64,
    pub width_pt: f64,
    pub height_pt: f64,
}

impl Default for OverlayState {
    fn default() -> Self {
        Self {
            shapes: Vec::new(),
            hover_to_clear: false,
            auto_clear_at: None,
            version: 0,
            origin_x: 0.0,
            origin_y: 0.0,
            width_pt: 0.0,
            height_pt: 0.0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct HudState {
    pub enabled: bool,
    pub visible: bool,
    pub reason: Option<String>,
    pub status: String,
    pub shapes: Vec<Value>,
    pub auto_clear_ms: Option<u64>,
}

/// Main-thread owner of the overlay windows.
pub struct HudServer {
    #[cfg(target_os = "macos")]
    mac: Option<crate::daemon::hud_macos::MacHud>,
}

impl HudServer {
    pub fn run(
        self,
        text: Arc<Mutex<String>>,
        overlay: Arc<Mutex<OverlayState>>,
        stop: Arc<AtomicBool>,
    ) {
        #[cfg(target_os = "macos")]
        if let Some(mac) = self.mac {
            mac.run(text, overlay, stop);
            return;
        }
        let _ = (text, overlay, stop);
    }
}

pub struct Hud {
    pub state: HudState,
    text: Arc<Mutex<String>>,
    overlay: Arc<Mutex<OverlayState>>,
}

impl Hud {
    /// Must be called on the process main thread so the AppKit windows can be built.
    pub fn new(cfg: &UiConfig) -> (Self, Option<HudServer>) {
        let enabled = cfg.hud
            && cfg.hud_style != "off"
            && std::env::var("SKYDRIVE_HUD").as_deref() != Ok("0");
        let text = Arc::new(Mutex::new("skydrive".to_string()));
        let overlay = Arc::new(Mutex::new(OverlayState::default()));
        let mut state = HudState {
            enabled,
            visible: false,
            reason: if enabled {
                None
            } else {
                Some("disabled by config".into())
            },
            status: "skydrive".into(),
            shapes: Vec::new(),
            auto_clear_ms: None,
        };
        let mut server = None;
        if enabled {
            #[cfg(target_os = "macos")]
            match crate::daemon::hud_macos::MacHud::create("skydrive", &cfg.hud_anchor) {
                Ok(mac) => {
                    state.visible = true;
                    server = Some(HudServer { mac: Some(mac) });
                }
                Err(reason) => {
                    state.reason = Some(reason);
                }
            }
            #[cfg(not(target_os = "macos"))]
            {
                state.reason = Some("hud not implemented on this platform".into());
            }
        }
        (
            Self {
                state,
                text,
                overlay,
            },
            server,
        )
    }

    pub fn text_slot(&self) -> Arc<Mutex<String>> {
        self.text.clone()
    }

    pub fn overlay_slot(&self) -> Arc<Mutex<OverlayState>> {
        self.overlay.clone()
    }

    pub fn set_status(&mut self, text: impl Into<String>) {
        let text = text.into();
        self.state.status = text.clone();
        if let Ok(mut slot) = self.text.lock() {
            *slot = text;
        }
    }

    /// Replace the annotation shapes (global points); empty clears.
    pub fn set_overlay(
        &mut self,
        shapes: Vec<OverlayShape>,
        raw: Vec<Value>,
        hover_to_clear: bool,
        auto_clear_ms: Option<u64>,
    ) {
        self.state.shapes = raw;
        self.state.auto_clear_ms = auto_clear_ms;
        if let Ok(mut slot) = self.overlay.lock() {
            slot.shapes = shapes;
            slot.hover_to_clear = hover_to_clear;
            slot.auto_clear_at =
                auto_clear_ms.map(|ms| Instant::now() + std::time::Duration::from_millis(ms));
            slot.version += 1;
        }
    }

    pub fn is_visible(&self) -> bool {
        self.state.visible
    }
}

/// Wait for the worker to finish while pumping the overlay (or sleeping when HUD is off).
pub fn wait_with_hud(
    server: Option<HudServer>,
    text: Arc<Mutex<String>>,
    overlay: Arc<Mutex<OverlayState>>,
    stop: Arc<AtomicBool>,
) {
    match server {
        Some(server) => server.run(text, overlay, stop),
        None => {
            while !stop.load(Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
        }
    }
}
