//! The guide's box (docs/assistant.md, Showing where to click): when Yoru
//! points at a place on screen (`mac_point`), a transparent window over the
//! screen with that place draws a ring round it and, beside it, Yoru with
//! the step on a pane of Liquid Glass. The page is `app/src/GuideBox.svelte`;
//! the glass is AppKit's own (`NSGlassEffectView`, under the page), since
//! a web page can't see the apps behind its window to blur them.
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

/// From now on core's boxes are drawn here. The window is made now, hidden:
/// making a webview brings the app to the front, which mustn't happen in
/// the middle of a guide (it takes the focus from the app being guided).
pub fn install(app: &AppHandle) {
    app.manage(GuideBox::default());
    let screen = crate::notch::screen_frames()
        .first()
        .copied()
        .unwrap_or((0.0, 0.0, 1440.0, 900.0));
    if let Err(e) = open(app, screen) {
        eprintln!("yoru: the guide's box: {e}");
    }
    let app = app.clone();
    yoru_core::mac::set_box_drawer(Box::new(move |shown| draw(&app, shown)));
    demo();
}

/// For checking the look by hand: started with `YORU_GUIDE_DEMO=1`, the app
/// shows a box in the middle of the main screen for 10 s, two seconds in.
fn demo() {
    if std::env::var_os("YORU_GUIDE_DEMO").is_none() {
        return;
    }
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(2));
        let (x, y, w, h) = crate::notch::screen_frames()
            .first()
            .copied()
            .unwrap_or((0.0, 0.0, 1440.0, 900.0));
        let _ = yoru_core::mac::point(
            [x + w / 2.0 - 90.0, y + h / 2.0 - 18.0, 180.0, 36.0],
            "Click here to add a file",
            10,
        );
    });
}

/// Where the page laid out the step's pane, in points of the window.
#[derive(Debug, Clone, Copy, serde::Deserialize)]
pub struct Pane {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    pub radius: f64,
}

/// The glass under the step's pane (`None`: away); false where macOS has no
/// Liquid Glass, and the page draws a pane of its own.
#[tauri::command]
pub fn guide_glass(app: AppHandle, pane: Option<Pane>) -> bool {
    if !mac::has_glass() {
        return false;
    }
    let main = app.clone();
    let _ = main.run_on_main_thread(move || {
        if let Some(window) = app.get_webview_window(LABEL) {
            mac::glass(&window, pane);
        }
    });
    true
}

#[tauri::command]
pub fn guide_box(state: State<'_, GuideBox>) -> Option<Drawn> {
    state.now.lock().unwrap().clone()
}

fn draw(app: &AppHandle, shown: Option<Shown>) {
    let Some(shown) = shown else {
        *app.state::<GuideBox>().now.lock().unwrap() = None;
        let _ = app.emit_to(LABEL, "guide-box", None::<Drawn>);
        let glass = app.clone();
        let _ = app.run_on_main_thread(move || {
            if let Some(window) = glass.get_webview_window(LABEL) {
                mac::glass(&window, None);
            }
        });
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
        // The last step's glass goes; the page puts it under the new pane.
        mac::glass(&window, None);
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
        // Made at startup and hidden till a box comes: WebKit would suspend
        // the page meanwhile, and it would sleep through the box.
        .background_throttling(tauri::utils::config::BackgroundThrottlingPolicy::Disabled)
        .build()?;
    let _ = window.set_ignore_cursor_events(true);
    Ok(window)
}

#[cfg(target_os = "macos")]
mod mac {
    use std::cell::RefCell;

    use objc2::rc::Retained;
    use objc2_app_kit::{
        NSAnimatablePropertyContainer, NSColor, NSGlassEffectView, NSGlassEffectViewStyle,
        NSScreen, NSWindow, NSWindowCollectionBehavior, NSWindowOrderingMode,
    };
    use objc2_foundation::{NSPoint, NSRect, NSSize};
    use tauri::WebviewWindow;

    use super::Pane;

    thread_local! {
        /// The glass under the step's pane: made once, on the main thread.
        static GLASS: RefCell<Option<Retained<NSGlassEffectView>>> = const { RefCell::new(None) };
    }

    /// Liquid Glass came with macOS 26.
    pub fn has_glass() -> bool {
        objc2::runtime::AnyClass::get(c"NSGlassEffectView").is_some()
    }

    /// The glass under `pane` (from the top left of the window), fading in;
    /// with none, fading out. Under the page, which is clear there. On the main thread.
    pub fn glass(window: &WebviewWindow, pane: Option<Pane>) {
        let Some(marker) = objc2::MainThreadMarker::new() else {
            return;
        };
        if !has_glass() {
            return;
        }
        let Some(ns) = ns(window) else { return };
        guarded("the glass", || {
            if let Some(content) = ns.contentView() {
                place(marker, &content, pane);
            }
        });
    }

    /// AppKit's exceptions must not cross into Rust: that aborts the app.
    fn guarded(what: &str, f: impl FnOnce()) {
        if let Err(e) = objc2::exception::catch(std::panic::AssertUnwindSafe(f)) {
            let why = e.map_or_else(|| "unknown".to_string(), |e| format!("{e:?}"));
            yoru_core::hostlog::line("guide", &format!("{what} failed: {why}"));
        }
    }

    fn place(marker: objc2::MainThreadMarker, content: &objc2_app_kit::NSView, pane: Option<Pane>) {
        GLASS.with(|glass| {
            let mut glass = glass.borrow_mut();
            let Some(pane) = pane else {
                if let Some(view) = glass.as_ref() {
                    view.animator().setAlphaValue(0.0);
                }
                return;
            };
            let view = glass.get_or_insert_with(|| {
                let view = NSGlassEffectView::new(marker);
                view.setStyle(NSGlassEffectViewStyle::Regular);
                view.setAlphaValue(0.0);
                // Below the webview, whose page is clear round its pane.
                content.addSubview_positioned_relativeTo(&view, NSWindowOrderingMode::Below, None);
                view
            });
            let height = content.bounds().size.height;
            let y = if content.isFlipped() {
                pane.y
            } else {
                height - pane.y - pane.h
            };
            view.setFrame(NSRect::new(
                NSPoint::new(pane.x, y),
                NSSize::new(pane.w, pane.h),
            ));
            view.setCornerRadius(pane.radius);
            view.animator().setAlphaValue(1.0);
        });
    }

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
        let Some(marker) = objc2::MainThreadMarker::new() else {
            return;
        };
        let Some(ns) = ns(window) else { return };
        // AppKit counts up from the bottom of the main screen.
        let main_height = NSScreen::screens(marker)
            .iter()
            .next()
            .map_or(screen.3, |s| s.frame().size.height);
        let origin = NSPoint::new(screen.0, main_height - screen.1 - screen.3);
        guarded("showing", || {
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
        });
    }

    pub fn hide(window: &WebviewWindow) {
        if let Some(ns) = ns(window) {
            guarded("hiding", || ns.orderOut(None));
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod mac {
    use tauri::WebviewWindow;

    use super::Pane;

    pub fn has_glass() -> bool {
        false
    }

    pub fn glass(_window: &WebviewWindow, _pane: Option<Pane>) {}

    pub fn show(window: &WebviewWindow, _screen: (f64, f64, f64, f64)) {
        let _ = window.show();
    }

    pub fn hide(window: &WebviewWindow) {
        let _ = window.hide();
    }
}
