// 0BSD — see LICENSE.
//! Tiny status HUD + click-through annotation overlay.
//!
//! On macOS the AppKit UI (menu-bar status item + overlay windows) lives in a small
//! helper process (`skydrive __hud`) so the capture daemon stays lean (~13 MB baseline
//! instead of ~44 MB with AppKit linked in). The daemon talks to the helper over its
//! stdin with one JSON `HudCommand` per line; if the helper dies or fails to start the
//! daemon keeps running with `hud_visible: false` (HUD loss is never fatal).

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::UiConfig;

/// A drawn hint, in global display points (top-left origin, y down).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "shape", rename_all = "snake_case")]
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
    pub auto_clear_at: Option<std::time::Instant>,
    pub version: u64,
}

impl Default for OverlayState {
    fn default() -> Self {
        Self {
            shapes: Vec::new(),
            hover_to_clear: false,
            auto_clear_at: None,
            version: 0,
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

/// One line of the daemon -> HUD helper protocol.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum HudCommand {
    Status {
        text: String,
    },
    Overlay {
        shapes: Vec<OverlayShape>,
        hover_to_clear: bool,
        auto_clear_ms: Option<u64>,
    },
    Quit,
}

#[cfg(target_os = "macos")]
struct HelperHud {
    child: std::process::Child,
    stdin: std::process::ChildStdin,
}

#[cfg(target_os = "macos")]
impl HelperHud {
    fn spawn(anchor: &str) -> Result<Self, String> {
        let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
        let mut child = std::process::Command::new(exe)
            .args(["__hud", "--anchor", anchor])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| format!("hud helper spawn failed: {e}"))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "hud helper has no stdin".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "hud helper has no stdout".to_string())?;
        let (tx, rx) = std::sync::mpsc::sync_channel::<Result<String, String>>(1);
        std::thread::spawn(move || {
            use std::io::BufRead;
            let mut reader = std::io::BufReader::new(stdout);
            let mut line = String::new();
            let first = match reader.read_line(&mut line) {
                Ok(0) => Err("hud helper exited before reporting ready".to_string()),
                Ok(_) => Ok(line.trim().to_string()),
                Err(e) => Err(format!("hud helper read failed: {e}")),
            };
            let _ = tx.send(first);
            // Keep draining stdout so the helper can never block on a full pipe.
            let mut sink = String::new();
            while reader.read_line(&mut sink).map(|n| n > 0).unwrap_or(false) {
                sink.clear();
            }
        });
        let first = match rx.recv_timeout(std::time::Duration::from_secs(4)) {
            Ok(Ok(line)) => line,
            Ok(Err(err)) => {
                let _ = child.kill();
                return Err(err);
            }
            Err(_) => {
                let _ = child.kill();
                return Err("hud helper did not answer within 4s".to_string());
            }
        };
        if first == "ready" {
            Ok(Self { child, stdin })
        } else {
            let _ = child.kill();
            let reason = first
                .strip_prefix("error:")
                .unwrap_or(&first)
                .trim()
                .to_string();
            Err(if reason.is_empty() {
                "hud helper failed".to_string()
            } else {
                reason
            })
        }
    }

    fn send(&mut self, command: &HudCommand) {
        use std::io::Write;
        if let Ok(mut line) = serde_json::to_string(command) {
            line.push('\n');
            let _ = self
                .stdin
                .write_all(line.as_bytes())
                .and_then(|_| self.stdin.flush());
        }
    }
}

#[cfg(target_os = "macos")]
impl Drop for HelperHud {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub struct Hud {
    pub state: HudState,
    #[cfg(target_os = "macos")]
    helper: Option<HelperHud>,
}

impl Hud {
    pub fn new(cfg: &UiConfig) -> Self {
        let enabled = cfg.hud
            && cfg.hud_style != "off"
            && std::env::var("SKYDRIVE_HUD").as_deref() != Ok("0");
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
        #[cfg(target_os = "macos")]
        let mut helper = None;
        if enabled {
            #[cfg(target_os = "macos")]
            match HelperHud::spawn(&cfg.hud_anchor) {
                Ok(child) => {
                    state.visible = true;
                    helper = Some(child);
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
        Self {
            state,
            #[cfg(target_os = "macos")]
            helper,
        }
    }

    #[cfg(target_os = "macos")]
    fn send(&mut self, command: &HudCommand) {
        if let Some(helper) = &mut self.helper {
            helper.send(command);
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn send(&mut self, _command: &HudCommand) {}

    pub fn set_status(&mut self, text: impl Into<String>) {
        let text = text.into();
        self.state.status = text.clone();
        self.send(&HudCommand::Status { text });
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
        self.send(&HudCommand::Overlay {
            shapes,
            hover_to_clear,
            auto_clear_ms,
        });
    }

    pub fn is_visible(&self) -> bool {
        self.state.visible
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hud_commands_roundtrip_as_json_lines() {
        let commands = vec![
            HudCommand::Status {
                text: "skydrive · click".into(),
            },
            HudCommand::Overlay {
                shapes: vec![
                    OverlayShape::Circle {
                        x: 1.5,
                        y: 2.5,
                        r: 10.0,
                    },
                    OverlayShape::Box {
                        x: 0.0,
                        y: 0.0,
                        w: 20.0,
                        h: 10.0,
                    },
                    OverlayShape::Arrow {
                        from: (1.0, 2.0),
                        to: (3.0, 4.0),
                    },
                ],
                hover_to_clear: true,
                auto_clear_ms: Some(1500),
            },
            HudCommand::Quit,
        ];
        for command in commands {
            let line = serde_json::to_string(&command).unwrap();
            let decoded: HudCommand = serde_json::from_str(&line).unwrap();
            assert_eq!(decoded, command);
        }
    }

    #[test]
    fn disabled_hud_never_spawns_a_helper() {
        let cfg = UiConfig {
            hud: false,
            hud_style: "off".into(),
            hud_anchor: "top-right".into(),
        };
        let hud = Hud::new(&cfg);
        assert!(!hud.state.enabled);
        assert!(!hud.is_visible());
        assert!(hud.state.reason.is_some());
    }
}
