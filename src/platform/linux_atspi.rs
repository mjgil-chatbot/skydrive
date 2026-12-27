// 0BSD — see LICENSE.
//! Linux accessibility semantics via AT-SPI2 over D-Bus (session bus -> a11y bus).
//! Reads the focused application's window tree (role, name, frame, state, text) and
//! exposes `press` (Action.DoAction) and `focus` (Component.GrabFocus).

use std::sync::Mutex;

use serde::Serialize;
use zbus::zvariant::{DynamicType, OwnedObjectPath, OwnedValue, Type};

use super::RawElement;
use crate::api::{ApiError, ErrorCode};

const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const COMPONENT: &str = "org.a11y.atspi.Component";
const ACTION: &str = "org.a11y.atspi.Action";
const TEXT: &str = "org.a11y.atspi.Text";
const REGISTRY_DEST: &str = "org.a11y.atspi.Registry";
const REGISTRY_PATH: &str = "/org/a11y/atspi/accessible/root";

const MAX_NODES: usize = 400;
const MAX_DEPTH: usize = 6;

// AT-SPI StateType bits.
const STATE_ACTIVE: u32 = 1;
const STATE_ENABLED: u32 = 8;
const STATE_FOCUSED: u32 = 12;
const STATE_SENSITIVE: u32 = 24;
const STATE_SHOWING: u32 = 25;

#[derive(Debug, Clone)]
struct NodeRef {
    bus: String,
    path: String,
}

pub struct Atspi {
    conn: zbus::blocking::Connection,
    registry: Mutex<Vec<NodeRef>>,
}

impl Atspi {
    /// Connect to the accessibility bus advertised by `org.a11y.Bus`.
    pub fn connect() -> Option<Self> {
        let session = zbus::blocking::Connection::session().ok()?;
        let reply = session
            .call_method(
                Some("org.a11y.Bus"),
                "/org/a11y/bus",
                Some("org.a11y.Bus"),
                "GetAddress",
                &(),
            )
            .ok()?;
        let address: String = reply.body().deserialize().ok()?;
        let conn = zbus::blocking::connection::Builder::address(address.as_str())
            .ok()?
            .build()
            .ok()?;
        Some(Self {
            conn,
            registry: Mutex::new(Vec::new()),
        })
    }

    fn call<R: serde::de::DeserializeOwned + Type>(
        &self,
        dest: &str,
        path: &str,
        iface: &str,
        method: &str,
    ) -> Result<R, String> {
        let reply = self
            .conn
            .call_method(Some(dest), path, Some(iface), method, &())
            .map_err(|e| e.to_string())?;
        reply.body().deserialize::<R>().map_err(|e| e.to_string())
    }

    fn call_with<A, R: serde::de::DeserializeOwned + Type>(
        &self,
        dest: &str,
        path: &str,
        iface: &str,
        method: &str,
        arg: A,
    ) -> Result<R, String>
    where
        A: Serialize + DynamicType,
    {
        let reply = self
            .conn
            .call_method(Some(dest), path, Some(iface), method, &arg)
            .map_err(|e| e.to_string())?;
        reply.body().deserialize::<R>().map_err(|e| e.to_string())
    }

    fn children(&self, node: &NodeRef) -> Vec<NodeRef> {
        let raw = match self.call::<Vec<(String, OwnedObjectPath)>>(
            &node.bus,
            &node.path,
            ACCESSIBLE,
            "GetChildren",
        ) {
            Ok(v) => v,
            Err(_) => return Vec::new(),
        };
        raw.into_iter()
            .map(|(bus, path)| NodeRef {
                bus: if bus.is_empty() {
                    node.bus.clone()
                } else {
                    bus
                },
                path: path.to_string(),
            })
            .collect()
    }

    /// Accessible `Name` property (AT-SPI2 exposes Name/Description as D-Bus properties;
    /// older servers also had GetName). Returns an empty string when unavailable.
    fn accessible_name(&self, node: &NodeRef) -> String {
        if let Ok(value) = self.call_with::<(&str, &str), OwnedValue>(
            &node.bus,
            &node.path,
            "org.freedesktop.DBus.Properties",
            "Get",
            ("org.a11y.atspi.Accessible", "Name"),
        ) {
            if let Ok(name) = String::try_from(value) {
                return name;
            }
        }
        self.call::<String>(&node.bus, &node.path, ACCESSIBLE, "GetName")
            .unwrap_or_default()
    }

    fn states(&self, node: &NodeRef) -> Vec<u32> {
        self.call::<Vec<u32>>(&node.bus, &node.path, ACCESSIBLE, "GetState")
            .unwrap_or_default()
    }

    fn has_state(states: &[u32], bit: u32) -> bool {
        states
            .get((bit / 32) as usize)
            .map(|word| word & (1u32 << (bit % 32)) != 0)
            .unwrap_or(false)
    }

    fn read_element(&self, node: &NodeRef, handle: u64) -> Option<RawElement> {
        let role: String = self
            .call(&node.bus, &node.path, ACCESSIBLE, "GetRoleName")
            .ok()?;
        let name = self.accessible_name(node);
        let states = self.states(node);
        let enabled =
            Self::has_state(&states, STATE_ENABLED) || Self::has_state(&states, STATE_SENSITIVE);
        let focused = Self::has_state(&states, STATE_FOCUSED);
        let showing = Self::has_state(&states, STATE_SHOWING);
        // GetExtents(0) = screen coordinates: x, y, width, height in pixels.
        let (x, y, width, height): (i32, i32, i32, i32) = self
            .call_with(&node.bus, &node.path, COMPONENT, "GetExtents", 0u32)
            .ok()?;
        if width <= 0 || height <= 0 {
            return None;
        }
        if !showing && !focused && role == "filler" {
            return None;
        }
        let role_lower = role.to_ascii_lowercase();
        let secure = role_lower.contains("password");
        let value = if secure {
            None
        } else if role_lower.contains("text")
            || role_lower.contains("entry")
            || role_lower.contains("label")
            || role_lower.contains("password")
        {
            self.call_with::<(i32, i32), String>(
                &node.bus,
                &node.path,
                TEXT,
                "GetText",
                (0i32, -1i32),
            )
            .ok()
            .map(|text| {
                if text.chars().count() > 4096 {
                    text.chars().take(4096).collect()
                } else {
                    text
                }
            })
        } else {
            None
        };
        Some(RawElement {
            handle,
            role,
            title: name,
            frame: [x as f64, y as f64, width as f64, height as f64],
            enabled,
            value,
            secure,
            focused,
        })
    }

    fn walk(
        &self,
        node: &NodeRef,
        depth: usize,
        out: &mut Vec<RawElement>,
        registry: &mut Vec<NodeRef>,
    ) {
        if out.len() >= MAX_NODES || depth > MAX_DEPTH {
            return;
        }
        let handle = registry.len() as u64 + 1;
        if let Some(element) = self.read_element(node, handle) {
            out.push(element);
            registry.push(node.clone());
        }
        if depth == MAX_DEPTH {
            return;
        }
        for child in self.children(node) {
            if out.len() >= MAX_NODES {
                break;
            }
            self.walk(&child, depth + 1, out, registry);
        }
    }

    pub fn active_window_elements(&self) -> Result<Vec<RawElement>, ApiError> {
        let registry_root = NodeRef {
            bus: REGISTRY_DEST.to_string(),
            path: REGISTRY_PATH.to_string(),
        };
        let apps = self.children(&registry_root);
        if apps.is_empty() {
            return Err(ApiError::new(
                ErrorCode::AccessibilityDenied,
                "AT-SPI registry lists no applications (is at-spi2-core running?)",
            ));
        }
        let app = apps
            .iter()
            .find(|a| Self::has_state(&self.states(a), STATE_ACTIVE))
            .cloned()
            .unwrap_or_else(|| apps[0].clone());
        let windows = self.children(&app);
        let window = windows
            .iter()
            .find(|w| Self::has_state(&self.states(w), STATE_ACTIVE))
            .or_else(|| {
                windows
                    .iter()
                    .find(|w| Self::has_state(&self.states(w), STATE_FOCUSED))
            })
            .or_else(|| windows.first())
            .cloned()
            .ok_or_else(|| {
                ApiError::new(ErrorCode::NoDisplay, "active application has no windows")
            })?;

        let mut elements = Vec::new();
        let mut registry = Vec::new();
        self.walk(&window, 0, &mut elements, &mut registry);
        *self.registry.lock().unwrap() = registry;
        Ok(elements)
    }

    fn node_for(&self, handle: u64) -> Option<NodeRef> {
        let guard = self.registry.lock().unwrap();
        guard.get(handle.checked_sub(1)? as usize).cloned()
    }

    pub fn recheck_element(&self, handle: u64) -> Option<RawElement> {
        let node = self.node_for(handle)?;
        self.read_element(&node, handle)
    }

    pub fn press_element(&self, handle: u64) -> Result<(), ApiError> {
        let node = self.node_for(handle).ok_or_else(|| {
            ApiError::new(
                ErrorCode::ElementChanged,
                "element handle is no longer valid",
            )
        })?;
        let ok: bool = self
            .call_with::<(i32,), bool>(&node.bus, &node.path, ACTION, "DoAction", (0i32,))
            .map_err(|e| {
                ApiError::new(
                    ErrorCode::AccessibilityDenied,
                    format!("AT-SPI DoAction failed: {e}"),
                )
            })?;
        if !ok {
            return Err(ApiError::new(
                ErrorCode::AccessibilityDenied,
                "AT-SPI DoAction returned false",
            ));
        }
        Ok(())
    }

    pub fn focus_element(&self, handle: u64) -> Result<(), ApiError> {
        let node = self.node_for(handle).ok_or_else(|| {
            ApiError::new(
                ErrorCode::ElementChanged,
                "element handle is no longer valid",
            )
        })?;
        let ok: bool = self
            .call(&node.bus, &node.path, COMPONENT, "GrabFocus")
            .map_err(|e| {
                ApiError::new(
                    ErrorCode::AccessibilityDenied,
                    format!("AT-SPI GrabFocus failed: {e}"),
                )
            })?;
        if !ok {
            return Err(ApiError::new(
                ErrorCode::AccessibilityDenied,
                "AT-SPI GrabFocus returned false",
            ));
        }
        Ok(())
    }
}
