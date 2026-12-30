// 0BSD — see LICENSE.
//! Linux backend: X11 capture (GetImage) + XTest input + AT-SPI2 semantics (D-Bus).
//! A Wayland session without X11 captures through the desktop portal's Screenshot
//! interface (capture-only; input reports `input_unavailable`).

use std::sync::Mutex;

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ClientMessageEvent, ConnectionExt as _, EventMask, ImageFormat,
};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;

use super::linux_atspi::Atspi;
use super::wayland::WaylandPortal;
use super::{Backend, DisplayInfo, Frame, Permissions, RawElement};
use crate::api::{ActiveWindowOut, ApiError, AppSelector, Button, Capabilities, ErrorCode};
use crate::keys::{Chord, Modifier};

const KEY_PRESS: u8 = 2;
const KEY_RELEASE: u8 = 3;
const BUTTON_PRESS: u8 = 4;
const BUTTON_RELEASE: u8 = 5;
const MOTION_NOTIFY: u8 = 6;

pub struct LinuxBackend {
    conn: Mutex<Option<RustConnection>>,
    keymap: Mutex<Option<Keymap>>,
    atspi: Mutex<Option<Atspi>>,
    /// Outer Option = connect attempted; inner = connected portal client.
    portal: Mutex<Option<Option<WaylandPortal>>>,
    wayland_dims: Mutex<(u32, u32)>,
}

#[derive(Clone)]
struct Keymap {
    min_keycode: u8,
    keysyms: Vec<u32>,
    keysyms_per_keycode: usize,
    root: u32,
}

impl Keymap {
    fn keycode(&self, keysym: u32) -> Option<u8> {
        let per = self.keysyms_per_keycode.max(1);
        for (index, chunk) in self.keysyms.chunks(per).enumerate() {
            if chunk.contains(&keysym) {
                return Some(self.min_keycode + index as u8);
            }
        }
        None
    }
}

impl LinuxBackend {
    pub fn new() -> Self {
        let conn = x11rb::connect(None).ok().map(|(c, _)| c);
        Self {
            conn: Mutex::new(conn),
            keymap: Mutex::new(None),
            atspi: Mutex::new(None),
            portal: Mutex::new(None),
            wayland_dims: Mutex::new((1920, 1080)),
        }
    }

    fn with_conn<T>(
        &self,
        f: impl FnOnce(&RustConnection) -> Result<T, ApiError>,
    ) -> Result<T, ApiError> {
        let guard = self.conn.lock().unwrap();
        let conn = guard.as_ref().ok_or_else(|| {
            ApiError::new(
                ErrorCode::NoDisplay,
                "no X11 display available (DISPLAY not set)",
            )
        })?;
        f(conn)
    }

    /// Lazily connect to the AT-SPI accessibility bus.
    fn with_atspi<T>(&self, f: impl FnOnce(&Atspi) -> T) -> Option<T> {
        let mut guard = self.atspi.lock().unwrap();
        if guard.is_none() {
            *guard = Atspi::connect();
        }
        guard.as_ref().map(f)
    }

    fn atspi_available(&self) -> bool {
        self.with_atspi(|_| ()).is_some()
    }

    fn with_portal<T>(&self, f: impl FnOnce(&WaylandPortal) -> T) -> Option<T> {
        let mut guard = self.portal.lock().unwrap();
        if guard.is_none() {
            *guard = Some(WaylandPortal::connect());
        }
        guard.as_ref().and_then(|portal| portal.as_ref()).map(f)
    }

    fn portal_available(&self) -> bool {
        self.with_portal(|_| ()).is_some()
    }

    fn is_wayland(&self) -> bool {
        self.conn.lock().unwrap().is_none()
            && (std::env::var_os("WAYLAND_DISPLAY").is_some() || self.portal_available())
    }

    fn x11_capture(&self, display: &DisplayInfo) -> Result<Frame, ApiError> {
        self.with_conn(|conn| {
            let root = display
                .display_id
                .parse::<u32>()
                .map_err(|_| ApiError::new(ErrorCode::NoDisplay, "invalid root window"))?;
            let reply = conn
                .get_image(
                    ImageFormat::Z_PIXMAP,
                    root,
                    0,
                    0,
                    display.width as u16,
                    display.height as u16,
                    !0u32,
                )
                .map_err(|e| ApiError::new(ErrorCode::CaptureDenied, format!("GetImage: {e}")))?
                .reply()
                .map_err(|e| ApiError::new(ErrorCode::CaptureDenied, format!("GetImage: {e}")))?;
            let setup = conn.setup();
            let lsb_first =
                setup.image_byte_order == x11rb::protocol::xproto::ImageOrder::LSB_FIRST;
            let bytes_per_pixel = setup
                .pixmap_formats
                .iter()
                .find(|f| f.depth == setup.roots[0].root_depth)
                .map(|f| (f.bits_per_pixel / 8) as usize)
                .unwrap_or(4);
            let data = &reply.data;
            let w = display.width as usize;
            let h = display.height as usize;
            let stride = data.len() / h.max(1);
            let mut rgba = vec![0u8; w * h * 4];
            for y in 0..h {
                for x in 0..w {
                    let s = y * stride + x * bytes_per_pixel;
                    let d = (y * w + x) * 4;
                    if s + 3 >= data.len() {
                        continue;
                    }
                    let (b, g, r) = if lsb_first {
                        (data[s], data[s + 1], data[s + 2])
                    } else {
                        (data[s + 2], data[s + 1], data[s])
                    };
                    rgba[d] = r;
                    rgba[d + 1] = g;
                    rgba[d + 2] = b;
                    rgba[d + 3] = 255;
                }
            }
            Ok(Frame::from_vec(display.width, display.height, rgba))
        })
    }

    fn keymap_for(&self, conn: &RustConnection) -> Result<Keymap, ApiError> {
        if let Some(map) = self.keymap.lock().unwrap().as_ref() {
            return Ok(map.clone());
        }
        let setup = conn.setup();
        let count = (setup.max_keycode - setup.min_keycode + 1) as u8;
        let reply = conn
            .get_keyboard_mapping(setup.min_keycode, count)
            .map_err(|e| {
                ApiError::new(
                    ErrorCode::InputUnavailable,
                    format!("keyboard mapping: {e}"),
                )
            })?
            .reply()
            .map_err(|e| {
                ApiError::new(
                    ErrorCode::InputUnavailable,
                    format!("keyboard mapping: {e}"),
                )
            })?;
        let map = Keymap {
            min_keycode: setup.min_keycode,
            keysyms: reply.keysyms,
            keysyms_per_keycode: reply.keysyms_per_keycode as usize,
            root: setup.roots[0].root,
        };
        *self.keymap.lock().unwrap() = Some(map.clone());
        Ok(map)
    }
    fn activate_app_x11(&self, selector: &AppSelector) -> Result<ActiveWindowOut, ApiError> {
        if selector.is_empty() {
            return Err(ApiError::bad_request(
                "activate_app needs app, bundle_id, name, path, or pid",
            ));
        }
        self.with_conn(|conn| {
            let root = conn.setup().roots[0].root;
            let window = x11_find_window(conn, selector).ok_or_else(|| {
                ApiError::bad_request(format!("no X11 window matches {}", selector.describe()))
            })?;
            let atom = conn
                .intern_atom(false, b"_NET_ACTIVE_WINDOW")
                .map_err(|e| {
                    ApiError::new(ErrorCode::InputUnavailable, format!("intern_atom: {e}"))
                })?
                .reply()
                .map_err(|e| {
                    ApiError::new(ErrorCode::InputUnavailable, format!("intern_atom: {e}"))
                })?
                .atom;
            let event = ClientMessageEvent::new(32, window, atom, [1u32, 0, 0, 0, 0]);
            conn.send_event(
                false,
                root,
                EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                event,
            )
            .map_err(|e| ApiError::new(ErrorCode::InputUnavailable, format!("send_event: {e}")))?;
            let _ = conn.flush();
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(1500);
            loop {
                if let Some(info) = x11_active_window_on(conn) {
                    if info.matches_selector(selector) {
                        return Ok(info);
                    }
                }
                if std::time::Instant::now() >= deadline {
                    return Err(ApiError::new(
                        ErrorCode::Timeout,
                        format!(
                            "activated {} but the active window did not change",
                            selector.describe()
                        ),
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(30));
            }
        })
    }
}

fn x11_intern(conn: &RustConnection, name: &[u8]) -> Option<u32> {
    conn.intern_atom(false, name)
        .ok()?
        .reply()
        .ok()
        .map(|r| r.atom)
}

fn x11_property_bytes(
    conn: &RustConnection,
    window: u32,
    property: u32,
    type_: u32,
    max: u32,
) -> Option<Vec<u8>> {
    let reply = conn
        .get_property(false, window, property, type_, 0, max)
        .ok()?
        .reply()
        .ok()?;
    Some(reply.value)
}

/// Best-effort X11 window description (WM_CLASS, _NET_WM_PID, _NET_WM_NAME, geometry).
fn x11_window_info(conn: &RustConnection, window: u32, root: u32) -> Option<ActiveWindowOut> {
    if window == 0 {
        return None;
    }
    let wm_class = conn
        .get_property(false, window, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 64)
        .ok()?
        .reply()
        .ok()?;
    let mut parts = wm_class.value.split(|b| *b == 0).filter(|p| !p.is_empty());
    let instance = parts.next().map(|p| String::from_utf8_lossy(p).to_string());
    let class = parts.next().map(|p| String::from_utf8_lossy(p).to_string());
    let app = class.or(instance);

    let net_name_atom = x11_intern(conn, b"_NET_WM_NAME");
    let utf8_atom = x11_intern(conn, b"UTF8_STRING");
    let mut title = None;
    if let (Some(prop), Some(type_)) = (net_name_atom, utf8_atom) {
        if let Some(bytes) = x11_property_bytes(conn, window, prop, type_, 256) {
            let text = String::from_utf8_lossy(&bytes).to_string();
            if !text.trim().is_empty() {
                title = Some(text);
            }
        }
    }
    if title.is_none() {
        let reply = conn
            .get_property(false, window, AtomEnum::WM_NAME, AtomEnum::STRING, 0, 256)
            .ok()
            .and_then(|c| c.reply().ok());
        if let Some(reply) = reply {
            let text = String::from_utf8_lossy(&reply.value).to_string();
            if !text.trim().is_empty() {
                title = Some(text);
            }
        }
    }

    let pid = x11_intern(conn, b"_NET_WM_PID")
        .and_then(|atom| {
            conn.get_property(false, window, atom, AtomEnum::CARDINAL, 0, 1)
                .ok()?
                .reply()
                .ok()
        })
        .and_then(|reply| reply.value32().and_then(|mut it| it.next()))
        .unwrap_or(0);

    let geo = conn.get_geometry(window).ok()?.reply().ok()?;
    let translated = conn
        .translate_coordinates(window, root, 0, 0)
        .ok()
        .and_then(|c| c.reply().ok());
    let (x, y) = translated
        .map(|t| (t.dst_x as f64, t.dst_y as f64))
        .unwrap_or((0.0, 0.0));

    Some(ActiveWindowOut {
        app: app.clone(),
        name: app,
        path: (pid > 0)
            .then(|| std::fs::read_link(format!("/proc/{pid}/exe")).ok())
            .flatten()
            .map(|p| p.to_string_lossy().to_string()),
        pid,
        title,
        bounds: Some([x, y, geo.width as f64, geo.height as f64]),
        layer: None,
        window_id: Some(window as u64),
        source: "x11".into(),
        mismatch: None,
    })
}

fn x11_active_window_on(conn: &RustConnection) -> Option<ActiveWindowOut> {
    let root = conn.setup().roots[0].root;
    let atom = x11_intern(conn, b"_NET_ACTIVE_WINDOW")?;
    let reply = conn
        .get_property(false, root, atom, AtomEnum::WINDOW, 0, 1)
        .ok()?
        .reply()
        .ok()?;
    let window = reply.value32().and_then(|mut it| it.next())?;
    x11_window_info(conn, window, root)
}

/// First top-level X11 window whose WM_CLASS/name/pid matches the selector.
fn x11_find_window(conn: &RustConnection, selector: &AppSelector) -> Option<u32> {
    let root = conn.setup().roots[0].root;
    let tree = conn.query_tree(root).ok()?.reply().ok()?;
    for window in tree.children {
        if let Some(info) = x11_window_info(conn, window, root) {
            if info.matches_selector(selector) {
                return Some(window);
            }
        }
        if let Some(pid) = selector.pid {
            if let Some(atom) = x11_intern(conn, b"_NET_WM_PID") {
                let win_pid = conn
                    .get_property(false, window, atom, AtomEnum::CARDINAL, 0, 1)
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .and_then(|reply| reply.value32().and_then(|mut it| it.next()));
                if win_pid == Some(pid) {
                    return Some(window);
                }
            }
        }
    }
    None
}

fn fake(
    conn: &RustConnection,
    event_type: u8,
    detail: u8,
    root: u32,
    x: i16,
    y: i16,
) -> Result<(), ApiError> {
    conn.xtest_fake_input(event_type, detail, 0, root, x, y, 0)
        .map_err(|e| ApiError::new(ErrorCode::InputUnavailable, format!("XTest: {e}")))?
        .check()
        .map_err(|e| ApiError::new(ErrorCode::InputUnavailable, format!("XTest: {e}")))?;
    let _ = conn.flush();
    Ok(())
}

fn keysym_for(key: &str) -> Option<u32> {
    let special = match key {
        "enter" => 0xff0d,
        "tab" => 0xff09,
        "esc" => 0xff1b,
        "backspace" => 0xff08,
        "delete" => 0xffff,
        "home" => 0xff50,
        "end" => 0xff57,
        "pageup" => 0xff55,
        "pagedown" => 0xff56,
        "left" => 0xff51,
        "up" => 0xff52,
        "right" => 0xff53,
        "down" => 0xff54,
        "space" => 0x0020,
        _ => 0,
    };
    if special != 0 {
        return Some(special);
    }
    let mut chars = key.chars();
    let ch = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    if ch.is_ascii() {
        Some(ch as u32)
    } else {
        Some(0x0100_0000 | (ch as u32))
    }
}

fn modifier_keysym(name: &str) -> Option<u32> {
    match name {
        "shift" => Some(0xffe1),
        "ctrl" => Some(0xffe3),
        "alt" => Some(0xffe9),
        "meta" => Some(0xffeb),
        _ => None,
    }
}

fn modifier_by_name(m: Modifier) -> Option<u32> {
    modifier_keysym(m.name())
}

impl Backend for LinuxBackend {
    fn name(&self) -> &'static str {
        if self.is_wayland() {
            "linux-wayland"
        } else {
            "linux-x11"
        }
    }

    fn capabilities(&self) -> Capabilities {
        let has_x11 = self.conn.lock().unwrap().is_some();
        let wayland_capture = !has_x11 && self.portal_available();
        Capabilities {
            capture: has_x11 || wayland_capture,
            input: has_x11,
            semantics: self.atspi_available(),
            wayland: !has_x11 && (wayland_capture || self.is_wayland()),
        }
    }

    fn permissions(&self) -> Permissions {
        let has_x11 = self.conn.lock().unwrap().is_some();
        let wayland_capture = !has_x11 && self.portal_available();
        Permissions {
            screen_recording: has_x11 || wayland_capture,
            accessibility: self.atspi_available(),
        }
    }

    fn displays(&self) -> Result<Vec<DisplayInfo>, ApiError> {
        if self.conn.lock().unwrap().is_some() {
            return self.with_conn(|conn| {
                let screen = &conn.setup().roots[0];
                Ok(vec![DisplayInfo {
                    monitor_id: "x11-0".into(),
                    display_id: screen.root.to_string(),
                    width: screen.width_in_pixels as u32,
                    height: screen.height_in_pixels as u32,
                    scale: 1.0,
                    origin_x: 0.0,
                    origin_y: 0.0,
                    primary: true,
                }])
            });
        }
        if self.portal_available() {
            let (width, height) = *self.wayland_dims.lock().unwrap();
            return Ok(vec![DisplayInfo {
                monitor_id: "wayland-0".into(),
                display_id: "wayland".into(),
                width,
                height,
                scale: 1.0,
                origin_x: 0.0,
                origin_y: 0.0,
                primary: true,
            }]);
        }
        Ok(Vec::new())
    }

    fn capture(&self, display: &DisplayInfo, _exclude_windows: &[u64]) -> Result<Frame, ApiError> {
        if self.conn.lock().unwrap().is_some() {
            return self.x11_capture(display);
        }
        let shot = self
            .with_portal(|portal| portal.screenshot())
            .ok_or_else(|| {
                ApiError::new(
                    ErrorCode::NoDisplay,
                    "no X11 display and no Wayland portal available",
                )
            })?;
        let (rgba, width, height) =
            shot.map_err(|msg| ApiError::new(ErrorCode::CaptureDenied, msg))?;
        *self.wayland_dims.lock().unwrap() = (width, height);
        Ok(Frame::from_vec(width, height, rgba))
    }

    fn active_window_elements(&self) -> Result<Vec<RawElement>, ApiError> {
        self.with_atspi(|atspi| atspi.active_window_elements())
            .unwrap_or_else(|| {
                Err(ApiError::new(
                    ErrorCode::AccessibilityDenied,
                    "AT-SPI accessibility bus unavailable (is at-spi2-core running?)",
                ))
            })
    }

    fn active_window(&self) -> Option<ActiveWindowOut> {
        self.with_conn(|conn| Ok(x11_active_window_on(conn)))
            .ok()
            .flatten()
    }

    fn active_window_elements_for(
        &self,
        app: Option<&AppSelector>,
    ) -> Result<Vec<RawElement>, ApiError> {
        if let Some(selector) = app {
            match self.active_window() {
                Some(window) if window.matches_selector(selector) => {}
                Some(window) => {
                    return Err(ApiError::bad_request(format!(
                        "no window for {} (active: app={:?} name={:?} title={:?} window_id={:?})",
                        selector.describe(),
                        window.app,
                        window.name,
                        window.title,
                        window.window_id
                    )));
                }
                None => return Err(ApiError::bad_request("no active window")),
            }
        }
        self.active_window_elements()
    }

    fn activate_app(&self, selector: &AppSelector) -> Result<ActiveWindowOut, ApiError> {
        if self.conn.lock().unwrap().is_none() {
            return Err(ApiError::new(
                ErrorCode::InputUnavailable,
                "activate_app requires X11",
            ));
        }
        self.activate_app_x11(selector)
    }

    fn open_app(&self, selector: &AppSelector) -> Result<ActiveWindowOut, ApiError> {
        if selector.is_empty() {
            return Err(ApiError::bad_request(
                "open_app needs app, bundle_id, name, path, or pid",
            ));
        }
        if let Ok(existing) = self.activate_app(selector) {
            return Ok(existing);
        }
        let program = selector
            .path
            .clone()
            .or_else(|| selector.app.clone())
            .or_else(|| selector.name.clone())
            .or_else(|| selector.bundle_id.clone())
            .ok_or_else(|| ApiError::bad_request("open_app needs app, bundle_id, name, or path"))?;
        std::process::Command::new(&program)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| ApiError::new(ErrorCode::InputUnavailable, format!("open_app: {e}")))?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(5000);
        loop {
            if let Ok(info) = self.activate_app(selector) {
                return Ok(info);
            }
            if std::time::Instant::now() >= deadline {
                return Err(ApiError::new(
                    ErrorCode::Timeout,
                    format!("{} did not open a window within 5s", selector.describe()),
                ));
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }

    fn recheck_element(&self, handle: u64) -> Option<RawElement> {
        self.with_atspi(|atspi| atspi.recheck_element(handle))
            .flatten()
    }

    fn pointer_position(&self) -> Option<(f64, f64)> {
        let guard = self.conn.lock().ok()?;
        let conn = guard.as_ref()?;
        let root = conn.setup().roots[0].root;
        let reply = conn.query_pointer(root).ok()?.reply().ok()?;
        Some((reply.root_x as f64, reply.root_y as f64))
    }

    fn move_pointer(&self, gx: f64, gy: f64) -> Result<(), ApiError> {
        self.with_conn(|conn| {
            let root = conn.setup().roots[0].root;
            fake(
                conn,
                MOTION_NOTIFY,
                0,
                root,
                gx.round() as i16,
                gy.round() as i16,
            )
        })
    }

    fn click(&self, gx: f64, gy: f64, button: Button, count: u32) -> Result<(), ApiError> {
        self.move_pointer(gx, gy)?;
        self.with_conn(|conn| {
            let root = conn.setup().roots[0].root;
            let code = match button {
                Button::Left => 1u8,
                Button::Middle => 2u8,
                Button::Right => 3u8,
            };
            for _ in 0..count.max(1) {
                fake(conn, BUTTON_PRESS, code, root, 0, 0)?;
                fake(conn, BUTTON_RELEASE, code, root, 0, 0)?;
            }
            Ok(())
        })
    }

    fn drag(&self, from: (f64, f64), to: (f64, f64), button: Button) -> Result<(), ApiError> {
        self.move_pointer(from.0, from.1)?;
        let code = match button {
            Button::Left => 1u8,
            Button::Middle => 2u8,
            Button::Right => 3u8,
        };
        self.with_conn(|conn| {
            let root = conn.setup().roots[0].root;
            fake(conn, BUTTON_PRESS, code, root, 0, 0)?;
            for step in 1..=8 {
                let t = step as f64 / 8.0;
                let x = from.0 + (to.0 - from.0) * t;
                let y = from.1 + (to.1 - from.1) * t;
                fake(
                    conn,
                    MOTION_NOTIFY,
                    0,
                    root,
                    x.round() as i16,
                    y.round() as i16,
                )?;
            }
            fake(conn, BUTTON_RELEASE, code, root, 0, 0)?;
            Ok(())
        })
    }

    fn scroll(&self, gx: f64, gy: f64, dx: i32, dy: i32) -> Result<(), ApiError> {
        self.move_pointer(gx, gy)?;
        self.with_conn(|conn| {
            let root = conn.setup().roots[0].root;
            let steps_y = ((dy.abs() + 39) / 40).max(if dy == 0 { 0 } else { 1 });
            let steps_x = ((dx.abs() + 39) / 40).max(if dx == 0 { 0 } else { 1 });
            let code_y = if dy < 0 { 4u8 } else { 5u8 };
            let code_x = if dx < 0 { 6u8 } else { 7u8 };
            for _ in 0..steps_y {
                fake(conn, BUTTON_PRESS, code_y, root, 0, 0)?;
                fake(conn, BUTTON_RELEASE, code_y, root, 0, 0)?;
            }
            for _ in 0..steps_x {
                fake(conn, BUTTON_PRESS, code_x, root, 0, 0)?;
                fake(conn, BUTTON_RELEASE, code_x, root, 0, 0)?;
            }
            Ok(())
        })
    }

    fn key(&self, chord: &Chord) -> Result<(), ApiError> {
        self.key_down(chord)?;
        std::thread::sleep(std::time::Duration::from_millis(8));
        self.key_up(chord)
    }

    fn key_down(&self, chord: &Chord) -> Result<(), ApiError> {
        self.with_conn(|conn| {
            let map = self.keymap_for(conn)?;
            for m in &chord.modifiers {
                if let Some(code) = modifier_by_name(*m).and_then(|s| map.keycode(s)) {
                    fake(conn, KEY_PRESS, code, map.root, 0, 0)?;
                }
            }
            let sym = if chord.key_is_modifier {
                modifier_keysym(&chord.key)
            } else {
                keysym_for(&chord.key)
            }
            .ok_or_else(|| ApiError::bad_request(format!("unsupported key: {}", chord.key)))?;
            let code = map.keycode(sym).ok_or_else(|| {
                ApiError::bad_request(format!("no keycode for key: {}", chord.key))
            })?;
            fake(conn, KEY_PRESS, code, map.root, 0, 0)
        })
    }

    fn key_up(&self, chord: &Chord) -> Result<(), ApiError> {
        self.with_conn(|conn| {
            let map = self.keymap_for(conn)?;
            let sym = if chord.key_is_modifier {
                modifier_keysym(&chord.key)
            } else {
                keysym_for(&chord.key)
            };
            if let Some(sym) = sym {
                if let Some(code) = map.keycode(sym) {
                    fake(conn, KEY_RELEASE, code, map.root, 0, 0)?;
                }
            }
            for m in chord.modifiers.iter().rev() {
                if let Some(code) = modifier_by_name(*m).and_then(|s| map.keycode(s)) {
                    fake(conn, KEY_RELEASE, code, map.root, 0, 0)?;
                }
            }
            Ok(())
        })
    }

    fn type_text(&self, text: &str, delay_ms: u64) -> Result<(), ApiError> {
        for ch in text.chars() {
            let chord = Chord {
                modifiers: Vec::new(),
                key: ch.to_string(),
                key_is_modifier: false,
            };
            self.key(&chord)?;
            if delay_ms > 0 {
                std::thread::sleep(std::time::Duration::from_millis(delay_ms));
            }
        }
        Ok(())
    }

    fn press_element(&self, handle: u64) -> Result<(), ApiError> {
        self.with_atspi(|atspi| atspi.press_element(handle))
            .unwrap_or_else(|| {
                Err(ApiError::new(
                    ErrorCode::AccessibilityDenied,
                    "AT-SPI accessibility bus unavailable (is at-spi2-core running?)",
                ))
            })
    }

    fn focus_element(&self, handle: u64) -> Result<(), ApiError> {
        self.with_atspi(|atspi| atspi.focus_element(handle))
            .unwrap_or_else(|| {
                Err(ApiError::new(
                    ErrorCode::AccessibilityDenied,
                    "AT-SPI accessibility bus unavailable (is at-spi2-core running?)",
                ))
            })
    }
}
