// 0BSD — see LICENSE.
//! macOS status pill: a borderless, click-through, non-activating NSPanel on its
//! own AppKit thread. Failure to create it is reported and never fatal.

use std::sync::mpsc::{Sender, channel};

use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2_app_kit::{
    NSBackingStoreType, NSColor, NSPanel, NSScreen, NSTextField, NSWindowStyleMask,
};
use objc2_foundation::{NSPoint, NSRect, NSSize, NSString};

enum Command {
    Text(String),
    Quit,
}

pub struct MacHud {
    tx: Sender<Command>,
}

impl MacHud {
    pub fn start(initial: &str) -> Result<Self, String> {
        let (tx, rx) = channel::<Command>();
        let (ready_tx, ready_rx) = channel::<Result<(), String>>();
        let initial = initial.to_string();
        std::thread::Builder::new()
            .name("skydrive-hud".into())
            .spawn(move || {
                let ok = unsafe { run_appkit(initial, rx, ready_tx.clone()) };
                if let Err(e) = ok {
                    let _ = ready_tx.send(Err(e));
                }
            })
            .map_err(|e| format!("cannot spawn hud thread: {e}"))?;
        match ready_rx.recv_timeout(std::time::Duration::from_secs(3)) {
            Ok(Ok(())) => Ok(Self { tx }),
            Ok(Err(e)) => Err(e),
            Err(_) => Err("hud did not start within 3s".into()),
        }
    }

    pub fn set_text(&self, text: &str) {
        let _ = self.tx.send(Command::Text(text.to_string()));
    }
}

impl Drop for MacHud {
    fn drop(&mut self) {
        let _ = self.tx.send(Command::Quit);
    }
}

unsafe fn run_appkit(
    initial: String,
    rx: std::sync::mpsc::Receiver<Command>,
    ready: Sender<Result<(), String>>,
) -> Result<(), String> {
    unsafe {
        let Some(mtm) = MainThreadMarker::new() else {
            return Err("HUD requires the main thread".into());
        };
        let screen =
            NSScreen::mainScreen(mtm).ok_or_else(|| "no screen available for HUD".to_string())?;
        let visible = screen.visibleFrame();
        let width = 180.0_f64;
        let height = 28.0_f64;
        let x = visible.origin.x + visible.size.width - width - 12.0;
        let y = visible.origin.y + visible.size.height - height - 12.0;

        let panel: Retained<NSPanel> = NSPanel::initWithContentRect_styleMask_backing_defer(
            mtm.alloc(),
            NSRect {
                origin: NSPoint { x, y },
                size: NSSize { width, height },
            },
            NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel,
            NSBackingStoreType::Buffered,
            false,
        );
        panel.setLevel(3); // NSFloatingWindowLevel
        panel.setIgnoresMouseEvents(true);
        panel.setOpaque(false);
        panel.setHasShadow(false);
        panel.setHidesOnDeactivate(false);

        let label: Retained<NSTextField> = NSTextField::initWithFrame(
            mtm.alloc(),
            NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(width, height)),
        );
        label.setStringValue(&NSString::from_str(&initial));
        label.setBezeled(false);
        label.setDrawsBackground(false);
        label.setEditable(false);
        label.setSelectable(false);
        label.setTextColor(Some(&NSColor::whiteColor()));
        label.setFont(Some(&objc2_app_kit::NSFont::systemFontOfSize(12.0)));
        panel.setContentView(Some(&label));
        panel.setBackgroundColor(Some(&NSColor::colorWithRed_green_blue_alpha(
            0.0, 0.0, 0.0, 0.55,
        )));
        panel.orderFrontRegardless();

        let _ = ready.send(Ok(()));

        loop {
            match rx.recv_timeout(std::time::Duration::from_millis(100)) {
                Ok(Command::Text(text)) => {
                    label.setStringValue(&NSString::from_str(&text));
                }
                Ok(Command::Quit) => {
                    panel.orderOut(None);
                    return Ok(());
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    panel.orderOut(None);
                    return Ok(());
                }
            }
        }
    }
}
