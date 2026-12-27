// 0BSD — see LICENSE.
//! Wayland capture via the XDG desktop portal `org.freedesktop.portal.Screenshot`.
//!
//! The specification names ScreenCast + PipeWire; the Screenshot portal is used instead
//! as a single-shot capture through the same portal infrastructure (the portal returns a
//! PNG file URI). Input stays unsupported on Wayland — `act` reports typed
//! `input_unavailable` because there is no X11 connection.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

const PORTAL_DEST: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const SCREENSHOT_IFACE: &str = "org.freedesktop.portal.Screenshot";
const REQUEST_IFACE: &str = "org.freedesktop.portal.Request";

pub struct WaylandPortal {
    conn: Connection,
    counter: AtomicU64,
}

fn normalize_sender(sender: &str) -> String {
    sender.trim_start_matches(':').replace('.', "_")
}

impl WaylandPortal {
    /// Connect to the session bus when running in a Wayland session.
    pub fn connect() -> Option<Self> {
        if std::env::var_os("WAYLAND_DISPLAY").is_none() {
            return None;
        }
        let conn = Connection::session().ok()?;
        Some(Self {
            conn,
            counter: AtomicU64::new(1),
        })
    }

    /// Take one screenshot through the portal; returns (rgba, width, height).
    /// Blocks until the user answers the portal dialog (or the portal has a stored
    /// permission).
    pub fn screenshot(&self) -> Result<(Vec<u8>, u32, u32), String> {
        let token = format!("skydrive{}", self.counter.fetch_add(1, Ordering::SeqCst));
        // Predict the request handle so the Response signal subscription exists before
        // the portal can answer (avoids a subscribe/call race).
        let sender = self
            .conn
            .unique_name()
            .map(|name| normalize_sender(name.as_str()))
            .unwrap_or_else(|| "unknown".to_string());
        let predicted = format!("{PORTAL_PATH}/request/{sender}/{token}");
        let predicted_proxy =
            Proxy::new(&self.conn, PORTAL_DEST, predicted.as_str(), REQUEST_IFACE)
                .map_err(|e| format!("portal request proxy: {e}"))?;
        let mut signals = predicted_proxy
            .receive_signal("Response")
            .map_err(|e| format!("portal signal subscription: {e}"))?;

        let mut options: HashMap<&str, Value<'_>> = HashMap::new();
        options.insert("handle_token", Value::from(token.clone()));
        options.insert("interactive", Value::from(false));
        let reply = self
            .conn
            .call_method(
                Some(PORTAL_DEST),
                PORTAL_PATH,
                Some(SCREENSHOT_IFACE),
                "Screenshot",
                &("", options),
            )
            .map_err(|e| format!("portal Screenshot call failed: {e}"))?;
        let handle: OwnedObjectPath = reply
            .body()
            .deserialize()
            .map_err(|e| format!("portal handle: {e}"))?;

        // Older portals may ignore the predicted handle path.
        let mut fallback_signals = None;
        if handle.as_str() != predicted {
            let proxy = Proxy::new(&self.conn, PORTAL_DEST, handle.as_str(), REQUEST_IFACE)
                .map_err(|e| format!("portal request proxy: {e}"))?;
            fallback_signals = Some(
                proxy
                    .receive_signal("Response")
                    .map_err(|e| format!("portal signal subscription: {e}"))?,
            );
        }

        let message = match fallback_signals.as_mut() {
            Some(iter) => iter.next(),
            None => signals.next(),
        }
        .ok_or_else(|| "portal closed without a response".to_string())?;
        let body = message.body();
        let (response, results): (u32, HashMap<String, OwnedValue>) = body
            .deserialize()
            .map_err(|e| format!("portal response: {e}"))?;
        if response != 0 {
            return Err(format!(
                "portal screenshot cancelled or denied (response {response})"
            ));
        }
        let uri_value = results
            .get("uri")
            .ok_or_else(|| "portal response has no uri".to_string())?;
        let uri: String =
            String::try_from(uri_value.clone()).map_err(|e| format!("portal uri value: {e}"))?;
        let path = crate::png_decode::file_uri_to_path(&uri)?;
        let bytes = std::fs::read(&path)
            .map_err(|e| format!("read portal screenshot {}: {e}", path.display()))?;
        crate::png_decode::decode_png(&bytes)
    }
}
