//! The guide's box (docs/assistant.md, Showing where to click): when Yoru
//! points at a place on screen (`mac_point`), a transparent window over the
//! screen with that place draws a pulsing box round it and its label. The
//! page is `app/src/GuideBox.svelte`.
//!
//! It is a window of Yoru's own process on purpose: the helper used to draw
//! it, and an AppKit window opened by a program inside Yoru.app is taken by
//! macOS for a second Yoru, which bounced in the Dock and took the focus.
//! This one takes no clicks and no focus; core (`yoru_core::mac`) notices
//! the click in the box and says when it goes.

use std::sync::Mutex;
use std::time::Duration;

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, State, WebviewUrl, WebviewWindowBuilder};
use yoru_core::mac::Shown;

pub const LABEL: &str = "guide-box";
/// The page fades the box out in this long before the window hides.
const FADE: Duration = Duration::from_millis(250);

/// The box, in points of the window.
#[derive(Debug, Clone, Serialize)]
pub struct Drawn {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    pub label: String,
}

/// The box shown now, for a page that loads after it was asked for.
#[derive(Default)]
pub struct GuideBox {
    now: Mutex<Option<Drawn>>,
}

/// From now on core's boxes are drawn here.
pub fn install(app: &AppHandle) {
    app.manage(GuideBox::default());
    let app = app.clone();
    yoru_core::mac::set_box_drawer(Box::new(move |shown| draw(&app, shown)));
}

#[tauri::command]
pub fn guide_box(state: State<'_, GuideBox>) -> Option<Drawn> {
    state.now.lock().unwrap().clone()
}

fn draw(app: &AppHandle, shown: Option<Shown>) {
    let Some(shown) = shown else {
        *app.state::<GuideBox>().now.lock().unwrap() = None;
        let _ = app.emit_to(LABEL, "guide-box", None::<Drawn>);
        let app = app.clone();
        std::thread::spawn(move || {
            std::thread::sleep(FADE);
            // Another box may have come meanwhile.
            if app.state::<GuideBox>().now.lock().unwrap().is_none() {
                let main = app.clone();
                let _ = main.run_on_main_thread(move || {
                    if let Some(window) = app.get_webview_window(LABEL) {
                        mac::hide(&window);
                    }
                });
            }
        });
        return;
    };
    let [x, y, w, h] = shown.frame;
    // The screen with the box's middle, else the first: CoreGraphics' frames, from the top left.
    let screens = crate::notch::screen_frames();
    let middle = (x + w / 2.0, y + h / 2.0);
    let screen = screens
        .iter()
        .copied()
        .find(|s| middle.0 >= s.0 && middle.0 < s.0 + s.2 && middle.1 >= s.1 && middle.1 < s.1 + s.3)
        .or_else(|| screens.first().copied())
        .unwrap_or((0.0, 0.0, 1440.0, 900.0));
    let drawn = Drawn { x: x - screen.0, y: y - screen.1, w, h, label: shown.label };
    *app.state::<GuideBox>().now.lock().unwrap() = Some(drawn.clone());
    let main = app.clone();
    let app = app.clone();
    let _ = main.run_on_main_thread(move || {
        let window = match app.get_webview_window(LABEL) {
            Some(w) => w,
            None => match open(&app, screen) {
                Ok(w) => w,
                Err(e) => return eprintln!("yoru: the guide's box: {e}"),
            },
        };
        mac::show(&window, screen);
        let _ = window.emit("guide-box", Some(drawn));
    });
}

fn open(app: &AppHandle, screen: (f64, f64, f64, f64)) -> tauri::Result<tauri::WebviewWindow> {
    let window = WebviewWindowBuilder::new(app, LABEL, WebviewUrl::App("index.html".into()))
        .initialization_script("window.__YORU_GUIDE__ = true;")
        .title("Yoru")
        .inner_size(screen.2, screen.3)
        .decorations(false)
        .transparent(true)
        .background_color(tauri::window::Color(0, 0, 0, 0))
        .shadow(false)
        .resizable(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .visible_on_all_workspaces(true)
        .focused(false)
        .focusable(false)
        .visible(false)
        .build()?;
    let _ = window.set_ignore_cursor_events(true);
    Ok(window)
}

#[cfg(target_os = "macos")]
mod mac {
    use objc2_app_kit::{NSColor, NSScreen, NSWindow, NSWindowCollectionBehavior};
    use objc2_foundation::{NSPoint, NSRect, NSSize};
    use tauri::WebviewWindow;

    /// Above everything, open menus included: a step may be a menu's item.
    const LEVEL: isize = 1000;

    fn ns(window: &WebviewWindow) -> Option<&NSWindow> {
        let ns: *mut NSWindow = window.ns_window().ok()?.cast();
        // SAFETY: Tauri hands over its live NSWindow; we're on the main thread.
        unsafe { ns.as_ref() }
    }

    /// Over `screen` (CoreGraphics' frame, from the top left of the main
    /// screen), in front without taking the focus. On the main thread.
    pub fn show(window: &WebviewWindow, screen: (f64, f64, f64, f64)) {
        let Some(marker) = objc2::MainThreadMarker::new() else { return };
        let Some(ns) = ns(window) else { return };
        // AppKit counts up from the bottom of the main screen.
        let main_height = NSScreen::screens(marker).iter().next().map_or(screen.3, |s| s.frame().size.height);
        let origin = NSPoint::new(screen.0, main_height - screen.1 - screen.3);
        ns.setOpaque(false);
        ns.setBackgroundColor(Some(&NSColor::clearColor()));
        ns.setHasShadow(false);
        ns.setIgnoresMouseEvents(true);
        ns.setLevel(LEVEL);
        ns.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::Stationary
                | NSWindowCollectionBehavior::FullScreenAuxiliary
                | NSWindowCollectionBehavior::IgnoresCycle,
        );
        ns.setFrame_display(NSRect::new(origin, NSSize::new(screen.2, screen.3)), true);
        ns.orderFrontRegardless();
    }

    pub fn hide(window: &WebviewWindow) {
        if let Some(ns) = ns(window) {
            ns.orderOut(None);
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod mac {
    use tauri::WebviewWindow;

    pub fn show(window: &WebviewWindow, _screen: (f64, f64, f64, f64)) {
        let _ = window.show();
    }

    pub fn hide(window: &WebviewWindow) {
        let _ = window.hide();
    }
}
