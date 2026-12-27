// 0BSD — see LICENSE.
#![allow(unused_unsafe)]
//! macOS menu-bar status item + click-through annotation overlay. Both are AppKit
//! objects created and pumped on the process main thread; failure is reported, never fatal.

use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use objc2::rc::Retained;
use objc2::{AnyThread, MainThreadMarker};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSColor, NSEvent, NSImage,
    NSImageView, NSMenu, NSMenuItem, NSPanel, NSScreen, NSSquareStatusItemLength, NSStatusBar,
    NSStatusBarButton, NSStatusItem, NSWindowStyleMask,
};
use objc2_core_graphics::{CGDisplayBounds, CGGetOnlineDisplayList, CGMainDisplayID};
use objc2_foundation::{NSData, NSDate, NSPoint, NSRect, NSRunLoop, NSSize, NSString};

use crate::daemon::hud::{HudCommand, OverlayShape, OverlayState};

struct OverlayScreen {
    frame: NSRect,
    panel: Retained<NSPanel>,
    view: Retained<NSImageView>,
}

pub struct MacHud {
    status_bar: Retained<NSStatusBar>,
    status_item: Retained<NSStatusItem>,
    status_item_button: Retained<NSStatusBarButton>,
    status_line: Retained<NSMenuItem>,
    overlay_screens: Vec<OverlayScreen>,
    main_top: f64,
    mtm: MainThreadMarker,
}

// Embedded menu-bar icon: the Gemini-generated cloud creature from the user's
// Downloads, rasterized at 512px, white knocked out, contrast-stretched, and
// reduced to a 44x44 template mask (alpha = inverse luminance).
const MENU_ICON_PNG: &[u8] = include_bytes!("../../assets/menu-icon.png");

impl MacHud {
    /// Create the overlays on the current (main) thread. `initial` seeds the
    /// status line; `anchor` is accepted for cross-platform call symmetry and
    /// ignored (the menu bar owns its own position).
    pub fn create(initial: &str, _anchor: &str) -> Result<Self, String> {
        unsafe {
            let Some(mtm) = MainThreadMarker::new() else {
                return Err("HUD requires the main thread".into());
            };
            // Accessory app (no Dock icon, no menu bar) — needed so AppKit connects to
            // the window server and the status item/overlay windows become visible.
            let app = NSApplication::sharedApplication(mtm);
            app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
            let (main_top, frames) = screen_layout(mtm);
            if frames.is_empty() {
                return Err("no screen available for HUD".to_string());
            }

            // Menu-bar status item: the embedded icon as a template image that
            // adapts to light/dark menu bars.
            let status_bar = NSStatusBar::systemStatusBar();
            let status_item = status_bar.statusItemWithLength(NSSquareStatusItemLength);
            let Some(status_item_button) = status_item.button(mtm) else {
                return Err("status item has no button".into());
            };
            let data = NSData::initWithBytes_length(
                NSData::alloc(),
                MENU_ICON_PNG.as_ptr() as *const std::ffi::c_void,
                MENU_ICON_PNG.len(),
            );
            let image = NSImage::initWithData(NSImage::alloc(), &data)
                .ok_or_else(|| "embedded menu icon failed to decode".to_string())?;
            image.setTemplate(true);
            image.setSize(NSSize::new(18.0, 18.0));
            status_item_button.setImage(Some(&image));
            status_item_button.setToolTip(Some(&NSString::from_str(initial)));

            // Dropdown menu: header, separator, and a live status line.
            let status_menu = NSMenu::new(mtm);
            let header = NSMenuItem::sectionHeaderWithTitle(&NSString::from_str(initial), mtm);
            status_menu.addItem(&header);
            status_menu.addItem(&NSMenuItem::separatorItem(mtm));
            let status_line = NSMenuItem::new(mtm);
            status_line.setTitle(&NSString::from_str(initial));
            status_line.setEnabled(false);
            status_menu.addItem(&status_line);
            status_item.setMenu(Some(&status_menu));

            // Overlay panels are created lazily on the first overlay command (and
            // dropped once cleared) so the idle HUD helper stays small.
            let overlay_screens = Vec::new();
            let _ = &frames;

            Ok(Self {
                status_bar,
                status_item,
                status_item_button,
                status_line,
                overlay_screens,
                main_top,
                mtm,
            })
        }
    }

    /// Create (or rebuild on display hot-plug) the per-display overlay panels. Returns
    /// true when the panels were rebuilt.
    fn ensure_overlay_screens(&mut self) -> bool {
        if !self.overlay_screens.is_empty() {
            let (main_top, frames) = screen_layout(self.mtm);
            let same = frames.len() == self.overlay_screens.len()
                && frames
                    .iter()
                    .zip(self.overlay_screens.iter())
                    .all(|(f, s)| {
                        f.origin.x == s.frame.origin.x
                            && f.origin.y == s.frame.origin.y
                            && f.size.width == s.frame.size.width
                            && f.size.height == s.frame.size.height
                    });
            if same && main_top == self.main_top {
                return false;
            }
            self.drop_overlay_screens();
        }
        let (main_top, frames) = screen_layout(self.mtm);
        for screen in &self.overlay_screens {
            unsafe {
                screen.panel.orderOut(None);
            }
        }
        self.overlay_screens = build_overlay_screens(self.mtm, &frames);
        self.main_top = main_top;
        true
    }

    /// Hide and drop every overlay panel (frees NSWindow/NSImageView memory while idle).
    fn drop_overlay_screens(&mut self) {
        for screen in &self.overlay_screens {
            unsafe {
                screen.panel.orderOut(None);
            }
        }
        self.overlay_screens.clear();
    }

    /// Pump the main-thread run loop from HUD commands (used by the helper process).
    /// Each tick runs inside its own autorelease pool so the `NSDate`/`NSString`/`NSImage`
    /// temporaries AppKit autoreleases are drained every tick instead of piling up for the
    /// lifetime of the helper (which previously kept the helper ~19 MB above idle after an
    /// overlay was cleared).
    fn run_commands(mut self, rx: Receiver<HudCommand>) {
        let mut overlay = OverlayState::default();
        let mut last_version: u64 = 0;
        let mut running = true;
        while running {
            objc2::rc::autoreleasepool(|_| {
                loop {
                    match rx.try_recv() {
                        Ok(HudCommand::Status { text }) => unsafe {
                            let ns = NSString::from_str(&text);
                            self.status_line.setTitle(&ns);
                            self.status_item_button.setToolTip(Some(&ns));
                        },
                        Ok(HudCommand::Overlay {
                            shapes,
                            hover_to_clear,
                            auto_clear_ms,
                        }) => {
                            overlay.shapes = shapes;
                            overlay.hover_to_clear = hover_to_clear;
                            overlay.auto_clear_at =
                                auto_clear_ms.map(|ms| Instant::now() + Duration::from_millis(ms));
                            overlay.version += 1;
                        }
                        Ok(HudCommand::Quit) => {
                            running = false;
                            break;
                        }
                        Err(std::sync::mpsc::TryRecvError::Empty) => break,
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                            running = false;
                            break;
                        }
                    }
                }
                if !running {
                    return;
                }
                if !overlay.shapes.is_empty() && self.ensure_overlay_screens() {
                    // Panels were just created or the screen layout changed (hot-plug):
                    // force a repaint on the new layout.
                    overlay.version += 1;
                }
                self.pump(&mut overlay, &mut last_version);
            });
            if !running {
                break;
            }
            // Idle cheaply: wake 2x/s when nothing is drawn, 20x/s while shapes are
            // on screen (auto-clear / hover-to-clear need the finer tick).
            let interval = if overlay.shapes.is_empty() { 0.5 } else { 0.05 };
            objc2::rc::autoreleasepool(|_| {
                let run_loop = NSRunLoop::currentRunLoop();
                let until = NSDate::dateWithTimeIntervalSinceNow(interval);
                run_loop.runUntilDate(&until);
            });
        }
        self.drop_overlay_screens();
        unsafe {
            self.status_bar.removeStatusItem(&self.status_item);
        }
    }

    /// One pump tick: expire / hover-clear shapes, repaint changed overlays.
    fn pump(&mut self, state: &mut OverlayState, last_version: &mut u64) {
        let mut dirty = state.version != *last_version;
        let mut clear = false;
        if !state.shapes.is_empty() {
            if let Some(at) = state.auto_clear_at {
                if Instant::now() >= at {
                    clear = true;
                }
            }
            if state.hover_to_clear {
                let loc = NSEvent::mouseLocation();
                // AppKit mouse location -> global display points (top-left origin).
                let gx = loc.x;
                let gy = self.main_top - loc.y;
                if state.shapes.iter().any(|s| s.contains(gx, gy)) {
                    clear = true;
                }
            }
        }
        if clear {
            state.shapes.clear();
            state.auto_clear_at = None;
            state.version += 1;
            dirty = true;
        }
        let visible = !state.shapes.is_empty();
        let mut renders: Vec<(usize, Vec<u8>, u32, u32)> = Vec::new();
        if dirty && visible {
            for (index, screen) in self.overlay_screens.iter().enumerate() {
                if shapes_intersect_screen(&state.shapes, &screen.frame, self.main_top) {
                    let (rgba, w, h) = render_overlay(&state.shapes, &screen.frame, self.main_top);
                    renders.push((index, rgba, w, h));
                }
            }
        }
        *last_version = state.version;
        if !dirty {
            // Nothing changed: leave the currently shown overlay windows alone.
            return;
        }
        if !visible {
            self.drop_overlay_screens();
            return;
        }
        for (index, rgba, w, h) in renders {
            let Some(screen) = self.overlay_screens.get(index) else {
                continue;
            };
            if let Ok(png) = crate::png_util::encode_png(&rgba, w, h) {
                unsafe {
                    let data = NSData::initWithBytes_length(
                        NSData::alloc(),
                        png.as_ptr() as *const std::ffi::c_void,
                        png.len(),
                    );
                    if let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) {
                        screen.view.setImage(Some(&image));
                        screen.panel.orderFrontRegardless();
                    }
                }
            }
        }
    }
}

/// Entry point for the `skydrive __hud` helper process: reports `ready` (or `error: …`)
/// on stdout, then serves `HudCommand` JSON lines from stdin until it closes (daemon
/// exit / kill) or a `quit` command arrives.
pub fn run_helper(anchor: &str) -> i32 {
    let hud = match objc2::rc::autoreleasepool(|_| MacHud::create("skydrive", anchor)) {
        Ok(hud) => hud,
        Err(reason) => {
            println!("error: {reason}");
            use std::io::Write as _;
            let _ = std::io::stdout().flush();
            return 1;
        }
    };
    println!("ready");
    {
        use std::io::Write as _;
        let _ = std::io::stdout().flush();
    }
    let (tx, rx) = std::sync::mpsc::channel::<HudCommand>();
    std::thread::spawn(move || {
        use std::io::BufRead;
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            let Ok(line) = line else { break };
            if line.trim().is_empty() {
                continue;
            }
            if let Ok(command) = serde_json::from_str::<HudCommand>(&line) {
                if tx.send(command).is_err() {
                    return;
                }
            }
        }
        // stdin closed: the daemon exited or was killed; quit the helper.
        let _ = tx.send(HudCommand::Quit);
    });
    hud.run_commands(rx);
    0
}

/// Current display layout as AppKit-style screen frames (bottom-left origin) plus the
/// main screen height. Uses CoreGraphics' live display list so hot-plugged displays
/// (and virtual displays) are seen without waiting for AppKit's cached NSScreen list.
fn screen_layout(mtm: MainThreadMarker) -> (f64, Vec<NSRect>) {
    let mut ids = [0u32; 16];
    let mut count: u32 = 0;
    let err = unsafe { CGGetOnlineDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) };
    if err.0 == 0 && count > 0 {
        let main_height = unsafe { CGDisplayBounds(CGMainDisplayID()) }.size.height;
        let mut frames = Vec::new();
        for &id in ids.iter().take(count as usize) {
            let bounds = unsafe { CGDisplayBounds(id) };
            frames.push(NSRect {
                origin: NSPoint {
                    x: bounds.origin.x,
                    y: main_height - bounds.origin.y - bounds.size.height,
                },
                size: NSSize {
                    width: bounds.size.width,
                    height: bounds.size.height,
                },
            });
        }
        return (main_height, frames);
    }
    // Fallback to NSScreen when CoreGraphics enumeration is unavailable.
    let mut frames = Vec::new();
    let screens = NSScreen::screens(mtm);
    for i in 0..screens.count() {
        frames.push(screens.objectAtIndex(i).frame());
    }
    let main_top = NSScreen::mainScreen(mtm)
        .map(|screen| {
            let frame = screen.frame();
            frame.origin.y + frame.size.height
        })
        .unwrap_or(0.0);
    (main_top, frames)
}

fn build_overlay_screens(mtm: MainThreadMarker, frames: &[NSRect]) -> Vec<OverlayScreen> {
    let mut overlay_screens = Vec::new();
    for &frame in frames {
        let panel: Retained<NSPanel> = unsafe {
            NSPanel::initWithContentRect_styleMask_backing_defer(
                mtm.alloc(),
                frame,
                NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        panel.setLevel(25); // NSStatusWindowLevel
        panel.setIgnoresMouseEvents(true);
        panel.setOpaque(false);
        panel.setHasShadow(false);
        panel.setHidesOnDeactivate(false);
        panel.setBackgroundColor(Some(&NSColor::clearColor()));
        let view: Retained<NSImageView> = unsafe {
            NSImageView::initWithFrame(mtm.alloc(), NSRect::new(NSPoint::new(0.0, 0.0), frame.size))
        };
        view.setEditable(false);
        panel.setContentView(Some(&view));
        unsafe {
            panel.orderOut(None);
        }
        overlay_screens.push(OverlayScreen { frame, panel, view });
    }
    overlay_screens
}

/// True when any shape's bounding box overlaps the screen (NSRect in AppKit coords).
fn shapes_intersect_screen(shapes: &[OverlayShape], frame: &NSRect, main_top: f64) -> bool {
    let sx0 = frame.origin.x;
    let sy0 = main_top - (frame.origin.y + frame.size.height);
    let sx1 = sx0 + frame.size.width;
    let sy1 = sy0 + frame.size.height;
    shapes.iter().any(|shape| {
        let (bx, by, bw, bh) = shape.bounds();
        bx + bw >= sx0 && bx <= sx1 && by + bh >= sy0 && by <= sy1
    })
}

fn render_overlay(shapes: &[OverlayShape], frame: &NSRect, main_top: f64) -> (Vec<u8>, u32, u32) {
    let width = frame.size.width.round().max(1.0) as usize;
    let height = frame.size.height.round().max(1.0) as usize;
    let mut buf = vec![0u8; width * height * 4];
    let color = [255u8, 96, 48, 235];
    for shape in shapes {
        // Global display points (top-left origin) -> overlay window-local pixels.
        let to_local = |gx: f64, gy: f64| -> (f64, f64) {
            let lx = gx - frame.origin.x;
            let ly = main_top - gy - frame.origin.y;
            (lx, ly)
        };
        match shape {
            OverlayShape::Circle { x, y, r } => {
                let (cx, cy) = to_local(*x, *y);
                draw_circle(&mut buf, width, height, cx, cy, *r, color);
            }
            OverlayShape::Box { x, y, w, h } => {
                let (x0, y0) = to_local(*x, *y);
                let (x1, y1) = to_local(x + w, y + h);
                draw_line(&mut buf, width, height, x0, y0, x1, y0, color);
                draw_line(&mut buf, width, height, x1, y0, x1, y1, color);
                draw_line(&mut buf, width, height, x1, y1, x0, y1, color);
                draw_line(&mut buf, width, height, x0, y1, x0, y0, color);
            }
            OverlayShape::Arrow { from, to } => {
                let (x0, y0) = to_local(from.0, from.1);
                let (x1, y1) = to_local(to.0, to.1);
                draw_line(&mut buf, width, height, x0, y0, x1, y1, color);
                let angle = (y1 - y0).atan2(x1 - x0);
                let head = 14.0;
                for spread in [-0.45_f64, 0.45_f64] {
                    let ax = x1 - head * (angle + spread).cos();
                    let ay = y1 - head * (angle + spread).sin();
                    draw_line(&mut buf, width, height, x1, y1, ax, ay, color);
                }
            }
        }
    }
    (buf, width as u32, height as u32)
}

const STROKE: f64 = 1.4;

fn stamp(buf: &mut [u8], w: usize, h: usize, cx: f64, cy: f64, radius: f64, color: [u8; 4]) {
    let min_x = ((cx - radius).floor()) as i64;
    let max_x = ((cx + radius).ceil()) as i64;
    let min_y = ((cy - radius).floor()) as i64;
    let max_y = ((cy + radius).ceil()) as i64;
    for py in min_y..=max_y {
        if py < 0 || py >= h as i64 {
            continue;
        }
        for px in min_x..=max_x {
            if px < 0 || px >= w as i64 {
                continue;
            }
            let dx = px as f64 - cx;
            let dy = py as f64 - cy;
            if dx * dx + dy * dy <= radius * radius {
                let i = (py as usize * w + px as usize) * 4;
                buf[i..i + 4].copy_from_slice(&color);
            }
        }
    }
}

fn draw_line(
    buf: &mut [u8],
    w: usize,
    h: usize,
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
    color: [u8; 4],
) {
    let dist = ((x1 - x0).powi(2) + (y1 - y0).powi(2)).sqrt();
    let steps = (dist * 2.0).ceil().max(1.0) as usize;
    for step in 0..=steps {
        let t = step as f64 / steps as f64;
        let x = x0 + (x1 - x0) * t;
        let y = y0 + (y1 - y0) * t;
        stamp(buf, w, h, x, y, STROKE, color);
    }
}

fn draw_circle(buf: &mut [u8], w: usize, h: usize, cx: f64, cy: f64, r: f64, color: [u8; 4]) {
    let steps = ((2.0 * std::f64::consts::PI * r.max(1.0)) * 2.0)
        .ceil()
        .max(24.0) as usize;
    let mut prev: Option<(f64, f64)> = None;
    for step in 0..=steps {
        let t = step as f64 / steps as f64 * 2.0 * std::f64::consts::PI;
        let p = (cx + r * t.cos(), cy + r * t.sin());
        if let Some(q) = prev {
            draw_line(buf, w, h, q.0, q.1, p.0, p.1, color);
        }
        prev = Some(p);
    }
}
