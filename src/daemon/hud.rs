// 0BSD — see LICENSE.
//! Tiny status HUD. On macOS a click-through floating pill owned by a dedicated
//! AppKit thread; everywhere else (and whenever creation fails) a state-only stub.
//! HUD loss is never fatal: the daemon keeps running with `hud_visible: false`.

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

pub struct Hud {
    pub state: HudState,
    #[cfg(target_os = "macos")]
    inner: Option<crate::daemon::hud_macos::MacHud>,
}

impl Hud {
    pub fn new(cfg: &UiConfig) -> Self {
        let enabled = cfg.hud
            && cfg.hud_style != "off"
            && std::env::var("SKYDRIVE_HUD").as_deref() != Ok("0");
        let mut hud = Self {
            state: HudState {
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
            },
            #[cfg(target_os = "macos")]
            inner: None,
        };
        if enabled {
            hud.try_start();
        }
        hud
    }

    fn try_start(&mut self) {
        #[cfg(target_os = "macos")]
        {
            match crate::daemon::hud_macos::MacHud::start("skydrive") {
                Ok(mac) => {
                    self.inner = Some(mac);
                    self.state.visible = true;
                    self.state.reason = None;
                }
                Err(reason) => {
                    self.state.visible = false;
                    self.state.reason = Some(reason);
                }
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            self.state.visible = false;
            self.state.reason = Some("hud not implemented on this platform".into());
        }
    }

    pub fn set_status(&mut self, text: impl Into<String>) {
        self.state.status = text.into();
        #[cfg(target_os = "macos")]
        if let Some(mac) = &self.inner {
            mac.set_text(&self.state.status);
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
