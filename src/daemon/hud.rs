// 0BSD — see LICENSE.
//! Tiny status HUD. On macOS the overlay is created and pumped on the process main
//! thread (AppKit requirement); a cross-thread text slot carries status updates.
//! HUD loss is never fatal: the daemon keeps running with `hud_visible: false`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::Value;

use crate::config::UiConfig;

#[derive(Debug, Clone)]
pub struct HudState {
    pub enabled: bool,
    pub visible: bool,
    pub reason: Option<String>,
    pub status: String,
    pub shapes: Vec<Value>,
    pub auto_clear_ms: Option<u64>,
}

/// Main-thread owner of the overlay window.
pub struct HudServer {
    #[cfg(target_os = "macos")]
    mac: Option<crate::daemon::hud_macos::MacHud>,
}

impl HudServer {
    pub fn run(self, text: Arc<Mutex<String>>, stop: Arc<AtomicBool>) {
        #[cfg(target_os = "macos")]
        if let Some(mac) = self.mac {
            mac.run(text, stop);
            return;
        }
        let _ = (text, stop);
    }
}

pub struct Hud {
    pub state: HudState,
    text: Arc<Mutex<String>>,
}

impl Hud {
    /// Must be called on the process main thread so the AppKit overlay can be built.
    /// Returns the daemon-side handle plus the main-thread overlay to pump.
    pub fn new(cfg: &UiConfig) -> (Self, Option<HudServer>) {
        let enabled = cfg.hud
            && cfg.hud_style != "off"
            && std::env::var("SKYDRIVE_HUD").as_deref() != Ok("0");
        let text = Arc::new(Mutex::new("skydrive".to_string()));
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
            match crate::daemon::hud_macos::MacHud::create("skydrive") {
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
            },
            server,
        )
    }

    pub fn text_slot(&self) -> Arc<Mutex<String>> {
        self.text.clone()
    }

    pub fn set_status(&mut self, text: impl Into<String>) {
        let text = text.into();
        self.state.status = text.clone();
        if let Ok(mut slot) = self.text.lock() {
            *slot = text;
        }
    }

    pub fn annotate(&mut self, shapes: Vec<Value>, auto_clear_ms: Option<u64>) {
        self.state.shapes = shapes;
        self.state.auto_clear_ms = auto_clear_ms;
    }

    pub fn is_visible(&self) -> bool {
        self.state.visible
    }
}

/// Wait for the worker to finish while pumping the overlay (or sleeping when HUD is off).
pub fn wait_with_hud(server: Option<HudServer>, text: Arc<Mutex<String>>, stop: Arc<AtomicBool>) {
    match server {
        Some(server) => server.run(text, stop),
        None => {
            while !stop.load(Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
        }
    }
}
