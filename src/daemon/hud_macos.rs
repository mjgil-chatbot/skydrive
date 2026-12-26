// 0BSD — see LICENSE.
#![allow(unused_unsafe)]
//! macOS menu-bar status item + click-through annotation overlay. Both are AppKit
//! objects created and pumped on the process main thread; failure is reported, never fatal.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use objc2::rc::Retained;
use objc2::{AnyThread, MainThreadMarker};
use objc2_app_kit::{
    NSBackingStoreType, NSColor, NSEvent, NSImage, NSImageView, NSMenu, NSMenuItem, NSPanel,
    NSScreen, NSSquareStatusItemLength, NSStatusBar, NSStatusBarButton, NSStatusItem,
    NSWindowStyleMask,
};
use objc2_foundation::{NSData, NSDate, NSPoint, NSRect, NSRunLoop, NSSize, NSString};

use crate::daemon::hud::{OverlayShape, OverlayState};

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
            let screen = NSScreen::mainScreen(mtm)
                .ok_or_else(|| "no screen available for HUD".to_string())?;
            let frame = screen.frame();
            let main_top = frame.origin.y + frame.size.height;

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

            // One full-screen transparent click-through overlay per display so shapes
            // render on every monitor, not just the primary one.
            let screens = NSScreen::screens(mtm);
            let mut overlay_screens = Vec::new();
            for i in 0..screens.count() {
                let screen = screens.objectAtIndex(i);
                let frame = screen.frame();
                let panel: Retained<NSPanel> = NSPanel::initWithContentRect_styleMask_backing_defer(
                    mtm.alloc(),
                    frame,
                    NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel,
                    NSBackingStoreType::Buffered,
                    false,
                );
                panel.setLevel(25); // NSStatusWindowLevel
                panel.setIgnoresMouseEvents(true);
                panel.setOpaque(false);
                panel.setHasShadow(false);
                panel.setHidesOnDeactivate(false);
                panel.setBackgroundColor(Some(&NSColor::clearColor()));
                let view: Retained<NSImageView> = NSImageView::initWithFrame(
                    mtm.alloc(),
                    NSRect::new(NSPoint::new(0.0, 0.0), frame.size),
                );
                view.setEditable(false);
                panel.setContentView(Some(&view));
                panel.orderOut(None);
                overlay_screens.push(OverlayScreen { frame, panel, view });
            }

            Ok(Self {
                status_bar,
                status_item,
                status_item_button,
                status_line,
                overlay_screens,
                main_top,
            })
        }
    }

    /// Pump the main-thread run loop, mirroring status text and overlay shapes.
    pub fn run(
        self,
        text: Arc<Mutex<String>>,
        overlay: Arc<Mutex<OverlayState>>,
        stop: Arc<AtomicBool>,
    ) {
        let mut last_text = String::new();
        let mut last_version: u64 = 0;
        while !stop.load(Ordering::SeqCst) {
            if let Ok(slot) = text.lock() {
                if *slot != last_text {
                    last_text = slot.clone();
                    unsafe {
                        let ns = NSString::from_str(&last_text);
                        self.status_line.setTitle(&ns);
                        self.status_item_button.setToolTip(Some(&ns));
                    }
                }
            }

            // Expire / hover-clear annotations, repaint when the state version changes.
            let (renders, visible) = {
                let mut state = overlay.lock().unwrap();
                let mut dirty = state.version != last_version;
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
                            let (rgba, w, h) =
                                render_overlay(&state.shapes, &screen.frame, self.main_top);
                            renders.push((index, rgba, w, h));
                        }
                    }
                }
                (renders, visible)
            };
            if let Ok(state) = overlay.lock() {
                last_version = state.version;
            }

            for screen in &self.overlay_screens {
                unsafe {
                    screen.panel.orderOut(None);
                }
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
            let _ = visible;

            // Idle cheaply: wake ~1x/s when nothing is drawn, 20x/s while shapes
            // are on screen (auto-clear / hover-to-clear need the finer tick).
            let has_shapes = overlay
                .lock()
                .map(|state| !state.shapes.is_empty())
                .unwrap_or(false);
            let interval = if has_shapes { 0.05 } else { 1.0 };
            let run_loop = NSRunLoop::currentRunLoop();
            let until = NSDate::dateWithTimeIntervalSinceNow(interval);
            run_loop.runUntilDate(&until);
        }
        unsafe {
            self.status_bar.removeStatusItem(&self.status_item);
            for screen in &self.overlay_screens {
                screen.panel.orderOut(None);
            }
        }
    }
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
