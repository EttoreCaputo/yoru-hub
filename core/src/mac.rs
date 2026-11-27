//! What the user is doing on the Mac, read when they ask Yoru
//! (docs/assistant.md, The Mac): what plays, the app in front and its page,
//! the screen's text. Nothing here watches: each call reads once.
//!
//! What plays comes from MediaRemote, the Now Playing of Control Center,
//! whatever app plays it. macOS lets only Apple's processes read it since
//! 15.4, so `/usr/bin/perl` (one of them) loads `yoru-nowplaying`, a small
//! library shipped next to the app (`audio/Sources/YoruNowPlaying`), and
//! prints it. Should Apple close that, Spotify's own AppleScript still
//! answers. The rest is `yoru-audio context` and `yoru-audio screen`.
//!
//! To guide the user ("where do I click?"), [`elements`] lists what the
//! window shows and where (`yoru-audio elements`), and [`point`] has the app
//! draw a box round one of them, and notices the user's click in it, so a
//! guide can go on to the next step: Yoru points, the user acts.

use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// The log's name for these lines.
const TARGET: &str = "mac-tools";
/// MediaRemote answers in well under a second.
const NOW_PLAYING_TIMEOUT: Duration = Duration::from_secs(8);
/// The first look at the app may wait on the Automation prompt.
const CONTEXT_TIMEOUT: Duration = Duration::from_secs(30);
/// The first text read by a new build of the helper prepares Vision's model:
/// up to a minute and a half on macOS 27.2 ([`warm`] does it ahead).
const SCREEN_TIMEOUT: Duration = Duration::from_secs(100);
/// A look to guide the user: about a second and a half. The helper bounds
/// its own Accessibility walk; past this the user would rather hear why.
const LOOK_TIMEOUT: Duration = Duration::from_secs(40);

/// Loads the library and calls it: the library's path is the argument.
const PERL: &str = r#"use DynaLoader; my $h = DynaLoader::dl_load_file($ARGV[0], 0) or die DynaLoader::dl_error() . "\n"; my $s = DynaLoader::dl_find_symbol($h, "yoru_now_playing") or die "no yoru_now_playing\n"; DynaLoader::dl_install_xsub("main::now_playing", $s); main::now_playing();"#;

/// Whether this Mac can be read at all.
pub fn available() -> bool {
    cfg!(target_os = "macos")
}

/// What plays now: title, artist, album, app, whether it plays, where it is.
/// `{"playing": false}` with nothing.
pub fn now_playing() -> Result<Value, String> {
    match media_remote() {
        Ok(v) => Ok(v),
        Err(e) => {
            crate::hostlog::line(TARGET, &format!("Now Playing unreadable ({e}), asking Spotify"));
            helper_json(&["spotify"], NOW_PLAYING_TIMEOUT)
        }
    }
}

fn media_remote() -> Result<Value, String> {
    let library = library().ok_or("yoru-nowplaying isn't installed with the app")?;
    let mut cmd = Command::new("/usr/bin/perl");
    cmd.args(["-e", PERL]).arg(&library);
    let v = run_json(cmd, NOW_PLAYING_TIMEOUT)?;
    if let Some(e) = v["error"].as_str() {
        return Err(e.to_string());
    }
    Ok(v)
}

/// The app in front, its window, the selected text, the browser's page and
/// what plays.
pub fn context() -> Result<Value, String> {
    // Asked here, in Yoru's own process: macOS shows no prompt for a helper.
    permissions::ask_accessibility();
    let mut v = helper_json(&["context"], CONTEXT_TIMEOUT)?;
    if let Ok(playing) = now_playing()
        && playing["title"].is_string()
    {
        v["now_playing"] = playing;
    }
    Ok(v)
}

/// The text on the front window, or on the whole main screen.
pub fn screen(whole: bool) -> Result<Value, String> {
    if !permissions::ask_screen() {
        return Err("Yoru isn't allowed to record the screen yet: turn him on in System Settings, Privacy & Security, Screen & System Audio Recording, then ask again".into());
    }
    let mut args = vec!["screen"];
    if whole {
        args.push("--whole");
    }
    with_shot(&mut args, |args| helper_json(args, SCREEN_TIMEOUT))
}

/// What the window the user works in shows (or the whole screen's), each
/// thing with an id [`point`] takes, and where it is.
pub fn elements(whole: bool) -> Result<Value, String> {
    permissions::ask_accessibility();
    permissions::ask_screen();
    let mut args = vec!["elements"];
    if whole {
        args.push("--whole");
    }
    let started = Instant::now();
    let v = with_shot(&mut args, |args| helper_json(args, LOOK_TIMEOUT)).inspect_err(|e| crate::hostlog::line(TARGET, &format!("look failed after {} ms: {e}", started.elapsed().as_millis())))?;
    crate::hostlog::line(
        TARGET,
        &format!("look at {}: {} things in {} ms ({})", v["app"].as_str().unwrap_or("?"), v["elements"].as_array().map_or(0, Vec::len), started.elapsed().as_millis(), v["times"].as_str().unwrap_or("")),
    );
    let seen = v["elements"].as_array().map(|list| list.iter().filter_map(|e| Some((e["id"].as_u64()?, frame_of(&e["frame"])?, e["label"].as_str().unwrap_or_default().to_string()))).collect()).unwrap_or_default();
    *SEEN.lock().unwrap() = seen;
    Ok(v)
}

// The pictures the reads were made from (docs/assistant.md, The Mac): kept
// in `shots/` in the data folder so the chat shows what Yoru saw, next to
// the text he was given. The model gets the text only.

/// The newest pictures kept; older ones go.
const SHOTS_KEPT: usize = 300;

thread_local! {
    /// The pictures taken by the tool running on this thread, for its chat line.
    static SHOTS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn shots_dir() -> Option<PathBuf> {
    crate::paths::data_dir().map(|d| d.join("shots"))
}

/// Run the helper with `--shot <file>` added, and remember the picture it saved.
fn with_shot(args: &mut Vec<&str>, run: impl FnOnce(&[&str]) -> Result<Value, String>) -> Result<Value, String> {
    let file = shots_dir().and_then(|dir| {
        std::fs::create_dir_all(&dir).ok()?;
        prune_shots(&dir);
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis());
        Some(dir.join(format!("{stamp}-{}.jpg", std::process::id() as u64 ^ thread_id())))
    });
    let path = file.as_ref().map(|f| f.to_string_lossy().into_owned());
    let mut all: Vec<&str> = args.clone();
    if let Some(path) = &path {
        all.extend(["--shot", path.as_str()]);
    }
    let v = run(&all)?;
    if let Some(file) = file.filter(|f| f.is_file())
        && let Some(name) = file.file_name().and_then(|n| n.to_str())
    {
        SHOTS.with(|s| s.borrow_mut().push(name.to_string()));
    }
    Ok(v)
}

/// A number for this thread, so two reads at once don't share a file name.
fn thread_id() -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    thread::current().id().hash(&mut h);
    h.finish() % 100_000
}

fn prune_shots(dir: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut names: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).filter(|p| p.extension().is_some_and(|x| x == "jpg")).collect();
    if names.len() < SHOTS_KEPT {
        return;
    }
    // The names start with the time: oldest first.
    names.sort();
    for old in &names[..names.len() + 1 - SHOTS_KEPT] {
        let _ = std::fs::remove_file(old);
    }
}

/// The pictures the tool that just ran on this thread took, emptied.
pub fn take_shots() -> Vec<String> {
    SHOTS.with(|s| std::mem::take(&mut *s.borrow_mut()))
}

/// The file of the picture `name` ([`take_shots`]), if it is still kept.
pub fn shot_file(name: &str) -> Option<PathBuf> {
    let plain = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.') && !name.starts_with('.');
    let file = shots_dir()?.join(name);
    (plain && file.is_file()).then_some(file)
}

/// The picture `name` as a `data:` URL, for the chat to show.
pub fn shot_data_url(name: &str) -> Option<String> {
    use base64::Engine;
    let bytes = std::fs::read(shot_file(name)?).ok()?;
    Some(format!("data:image/jpeg;base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes)))
}

/// The things [`elements`] saw last: id, frame, label.
static SEEN: Mutex<Vec<(u64, [f64; 4], String)>> = Mutex::new(Vec::new());

fn frame_of(v: &Value) -> Option<[f64; 4]> {
    let n: Vec<f64> = v.as_array()?.iter().filter_map(Value::as_f64).collect();
    (n.len() == 4 && n[2] > 0.0 && n[3] > 0.0).then(|| [n[0], n[1], n[2], n[3]])
}

/// Where the thing `id` of the last [`elements`] is, and what it says.
pub fn seen(id: u64) -> Option<([f64; 4], String)> {
    SEEN.lock().unwrap().iter().find(|(i, ..)| *i == id).map(|(_, f, l)| (*f, l.clone()))
}

// The box. The app draws it in a window of its own process ([`set_box_drawer`]):
// a helper that opens an AppKit window from inside Yoru.app is taken by macOS
// for a second Yoru, which bounces in the Dock and takes the focus. Without
// the app (the CLI) the helper still draws it. Here the box's life is kept:
// when it goes, and whether the user clicked in it, for a guide that waits.

/// A box to draw: `frame` in screen points from the top left of the main
/// screen, `label` beside it. `None` takes it away.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Shown {
    pub frame: [f64; 4],
    pub label: String,
}

pub type BoxDrawer = Box<dyn Fn(Option<Shown>) + Send + Sync>;
static DRAWER: OnceLock<BoxDrawer> = OnceLock::new();

/// The app draws the box from now on.
pub fn set_box_drawer(drawer: BoxDrawer) {
    let _ = DRAWER.set(drawer);
}

/// How a box went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gone {
    /// The user clicked in it: they did the step.
    Clicked,
    /// Its time ran out.
    Time,
    /// Yoru took it away, or a new request came.
    Stopped,
}

#[derive(Default)]
struct BoxState {
    /// Each box gets the next number; a box's watcher ends when it changes.
    generation: u64,
    /// How the box `generation` went, once it did.
    gone: Option<Gone>,
    /// The helper drawing it, without the app.
    helper: Option<Child>,
}

static BOX: Mutex<BoxState> = Mutex::new(BoxState { generation: 0, gone: None, helper: None });
static BOX_GONE: Condvar = Condvar::new();
/// How often the mouse is looked at while a box is shown.
const CLICK_EVERY: Duration = Duration::from_millis(25);
/// Room round the box that still counts as a click in it.
const CLICK_SLACK: f64 = 10.0;

/// A box round `frame` (screen points, from the top left) with `label`
/// beside it, over every app, for `seconds` or until the user clicks in it.
/// The one before goes. Returns the box's number, for [`wait_point`].
pub fn point(frame: [f64; 4], label: &str, seconds: u32) -> Result<u64, String> {
    clear_point();
    let generation = {
        let mut state = BOX.lock().unwrap();
        state.generation += 1;
        state.gone = None;
        state.generation
    };
    match DRAWER.get() {
        Some(draw) => draw(Some(Shown { frame, label: label.to_string() })),
        None => {
            let mut cmd = Command::new(crate::meetings::helper().map_err(|e| e.to_string())?);
            let text = frame.iter().map(|n| format!("{n:.0}")).collect::<Vec<_>>().join(",");
            // The helper's own time and click are not used: the watcher below decides.
            cmd.args(["highlight", "--frame", &text, "--label", label, "--seconds", &(seconds + 5).to_string()]);
            let child = cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().map_err(|e| e.to_string())?;
            BOX.lock().unwrap().helper = Some(child);
        }
    }
    let until = Instant::now() + Duration::from_secs(seconds.into());
    let _ = thread::Builder::new().name("yoru-guide-box".into()).spawn(move || watch_box(generation, frame, until));
    Ok(generation)
}

/// Follow the box `generation` until the user clicks in it or its time runs out.
fn watch_box(generation: u64, frame: [f64; 4], until: Instant) {
    let inside = |(x, y): (f64, f64)| {
        x >= frame[0] - CLICK_SLACK && x <= frame[0] + frame[2] + CLICK_SLACK && y >= frame[1] - CLICK_SLACK && y <= frame[1] + frame[3] + CLICK_SLACK
    };
    // A button already down when the box came is not a click in it.
    let mut was_down = mouse::down();
    loop {
        thread::sleep(CLICK_EVERY);
        if BOX.lock().unwrap().generation != generation {
            return;
        }
        let down = mouse::down();
        if down && !was_down && mouse::location().is_some_and(inside) {
            return end_box(generation, Gone::Clicked);
        }
        was_down = down;
        if Instant::now() >= until {
            return end_box(generation, Gone::Time);
        }
    }
}

/// The box `generation` went: take it off the screen and wake who waits on it.
fn end_box(generation: u64, gone: Gone) {
    let mut state = BOX.lock().unwrap();
    if state.generation != generation || state.gone.is_some() {
        return;
    }
    state.gone = Some(gone);
    let helper = state.helper.take();
    drop(state);
    take_off(helper);
    BOX_GONE.notify_all();
}

fn take_off(helper: Option<Child>) {
    if let Some(draw) = DRAWER.get() {
        draw(None);
    }
    if let Some(mut child) = helper {
        // SIGTERM fades it; a box already gone is only reaped.
        if child.try_wait().ok().flatten().is_none() {
            let _ = Command::new("/bin/kill").arg(child.id().to_string()).status();
        }
        let _ = child.wait();
    }
}

/// The guide's looks since the last box or the turn's start ([`look_counted`]).
static LOOKS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Count a look by the guide (`mac_look`): how many in a row, this one too.
/// A box, or a new turn, starts the count again.
pub fn look_counted() -> u32 {
    LOOKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1
}

/// Take the box away, if one is shown; who waits on it hears [`Gone::Stopped`].
/// The guide's count of looks starts again ([`look_counted`]).
pub fn clear_point() {
    LOOKS.store(0, std::sync::atomic::Ordering::Relaxed);
    let generation = BOX.lock().unwrap().generation;
    end_box(generation, Gone::Stopped);
}

/// Wait until the box `generation` goes, and say how.
pub fn wait_point(generation: u64) -> Gone {
    let mut state = BOX.lock().unwrap();
    loop {
        if state.generation != generation {
            return Gone::Stopped;
        }
        if let Some(gone) = state.gone {
            return gone;
        }
        state = BOX_GONE.wait(state).unwrap();
    }
}

/// The mouse, from the window server: no permission needed, any thread.
mod mouse {
    pub fn down() -> bool {
        crate::pointer::button_down()
    }

    /// The pointer, in screen points from the top left of the main screen.
    pub fn location() -> Option<(f64, f64)> {
        crate::pointer::pointer().map(|p| (p.x, p.y))
    }
}

/// What [`elements`] saw, as the model reads it: a line each, `id role
/// "label" at x,y size w×h`.
pub fn describe_elements(v: &Value) -> String {
    let what = match v["window"].as_str().filter(|w| !w.is_empty()) {
        Some(window) => format!("{}, window \"{window}\"", v["app"].as_str().unwrap_or_default()),
        None => format!("{} (the whole screen)", v["app"].as_str().unwrap_or_default()),
    };
    let mut out = format!("{what}. Screen points from the top left; ids for mac_point.\n");
    if v["accessibility"] == "not_allowed" {
        out.push_str("(Yoru isn't allowed Accessibility: only text read from the screen, no controls.)\n");
    }
    if v["screen_recording"] == "not_allowed" {
        out.push_str("(Yoru isn't allowed Screen Recording: only the controls, no text read from the screen.)\n");
    }
    for e in v["elements"].as_array().into_iter().flatten() {
        let Some([x, y, w, h]) = frame_of(&e["frame"]) else { continue };
        let off = if e["enabled"] == false { " (disabled)" } else { "" };
        out.push_str(&format!("{} {} \"{}\"{off} at {x:.0},{y:.0} size {w:.0}x{h:.0}\n", e["id"], e["role"].as_str().unwrap_or("text"), e["label"].as_str().unwrap_or_default()));
    }
    if v["cut"] == true {
        out.push_str("(more not listed)\n");
    }
    out
}

/// Read a word in the background, so the first [`screen`] after an install
/// doesn't wait for Vision's model.
pub fn warm() {
    if !available() {
        return;
    }
    let _ = thread::Builder::new().name("yoru-mac-warm".into()).spawn(|| {
        if let Err(e) = helper_json(&["warm-text"], SCREEN_TIMEOUT) {
            crate::hostlog::line(TARGET, &format!("warming the text reader: {e}"));
        }
    });
}

/// The permissions the helper's reads need, asked by this process: Yoru's.
/// The helper started by Yoru then has them too.
#[cfg(target_os = "macos")]
mod permissions {
    use std::ffi::c_void;

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        static kAXTrustedCheckOptionPrompt: *const c_void;
        fn AXIsProcessTrusted() -> bool;
        fn AXIsProcessTrustedWithOptions(options: *const c_void) -> bool;
        fn CGPreflightScreenCaptureAccess() -> bool;
        fn CGRequestScreenCaptureAccess() -> bool;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFBooleanTrue: *const c_void;
        static kCFTypeDictionaryKeyCallBacks: c_void;
        static kCFTypeDictionaryValueCallBacks: c_void;
        fn CFDictionaryCreate(allocator: *const c_void, keys: *const *const c_void, values: *const *const c_void, count: isize, key_cb: *const c_void, value_cb: *const c_void) -> *const c_void;
        fn CFRelease(cf: *const c_void);
    }

    /// Accessibility, for the window's title and the selection: macOS adds
    /// Yoru to System Settings' list and says where to turn him on. Once.
    pub fn ask_accessibility() {
        unsafe {
            if AXIsProcessTrusted() {
                return;
            }
            let (key, value) = (kAXTrustedCheckOptionPrompt, kCFBooleanTrue);
            let options = CFDictionaryCreate(std::ptr::null(), &key, &value, 1, &kCFTypeDictionaryKeyCallBacks as *const c_void, &kCFTypeDictionaryValueCallBacks as *const c_void);
            AXIsProcessTrustedWithOptions(options);
            CFRelease(options);
        }
    }

    /// Screen Recording: whether Yoru has it, asking when not.
    pub fn ask_screen() -> bool {
        unsafe { CGPreflightScreenCaptureAccess() || CGRequestScreenCaptureAccess() }
    }
}

#[cfg(not(target_os = "macos"))]
mod permissions {
    pub fn ask_accessibility() {}
    pub fn ask_screen() -> bool {
        false
    }
}

/// `yoru-nowplaying`: next to the app, where the bundle puts it.
fn library() -> Option<PathBuf> {
    crate::sidecar::find_program("yoru-nowplaying", "YORU_NOW_PLAYING")
}

fn helper_json(args: &[&str], timeout: Duration) -> Result<Value, String> {
    let mut cmd = Command::new(crate::meetings::helper().map_err(|e| e.to_string())?);
    cmd.args(args);
    let v = run_json(cmd, timeout)?;
    match v["error"].as_str() {
        Some(e) => Err(v["message"].as_str().map_or_else(|| e.to_string(), String::from)),
        None => Ok(v),
    }
}

/// Run `cmd` and read the JSON object it prints, killing it after `timeout`.
fn run_json(mut cmd: Command, timeout: Duration) -> Result<Value, String> {
    let program = cmd.get_program().to_string_lossy().into_owned();
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| format!("{program}: {e}"))?;
    let mut stdout = child.stdout.take().expect("piped");
    let mut stderr = child.stderr.take().expect("piped");
    let out = thread::spawn(move || {
        let mut s = String::new();
        let _ = stdout.read_to_string(&mut s);
        s
    });
    let err = thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s);
        s
    });
    let until = Instant::now() + timeout;
    loop {
        if child.try_wait().map_err(|e| e.to_string())?.is_some() {
            break;
        }
        if Instant::now() >= until {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("{program} took too long"));
        }
        thread::sleep(Duration::from_millis(50));
    }
    let (out, err) = (out.join().unwrap_or_default(), err.join().unwrap_or_default());
    // The last line: the helper's events come before its answer.
    let line = out.lines().rev().find(|l| l.trim_start().starts_with('{')).unwrap_or_default();
    serde_json::from_str(line).map_err(|_| {
        let said = if err.trim().is_empty() { out.trim() } else { err.trim() };
        format!("{program}: {}", if said.is_empty() { "no answer" } else { said })
    })
}

/// Seconds as `m:ss`.
fn clock(seconds: f64) -> String {
    let s = seconds.max(0.0).round() as u64;
    format!("{}:{:02}", s / 60, s % 60)
}

/// What plays, as a line for the model ("Spotify, playing: Title by Artist
/// (Album), 1:02 of 3:40").
pub fn describe_playing(v: &Value) -> String {
    let Some(title) = v["title"].as_str() else {
        return "nothing is playing".into();
    };
    let mut line = format!("{}, {}: {title}", v["app"].as_str().unwrap_or("an app"), if v["playing"] == true { "playing" } else { "paused" });
    if let Some(artist) = v["artist"].as_str().filter(|a| !a.is_empty()) {
        line.push_str(&format!(" by {artist}"));
    }
    if let Some(album) = v["album"].as_str().filter(|a| !a.is_empty()) {
        line.push_str(&format!(" ({album})"));
    }
    match (v["position_s"].as_f64(), v["duration_s"].as_f64()) {
        (Some(p), Some(d)) if d > 0.0 => line.push_str(&format!(", {} of {}", clock(p), clock(d))),
        _ => {}
    }
    line
}

/// The context as the model reads it: what isn't there is left out.
pub fn describe_context(v: &Value) -> Value {
    let mut out = json!({"app": v["app"]});
    for key in ["window", "page", "selected_text"] {
        if !v[key].is_null() {
            out[key] = v[key].clone();
        }
    }
    if v["accessibility"] == "not_allowed" {
        out["note"] = json!("Yoru isn't allowed to read windows yet (System Settings, Privacy & Security, Accessibility): no window title or selection.");
    }
    if v["page"]["error"] == "not_allowed" {
        out["page"] = json!({"note": "Yoru isn't allowed to read this browser (System Settings, Privacy & Security, Automation)."});
    }
    if !v["now_playing"].is_null() {
        out["now_playing"] = json!(describe_playing(&v["now_playing"]));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playing_reads_as_a_line() {
        let v = json!({"app": "Spotify", "playing": true, "title": "Song", "artist": "Band", "album": "Record", "position_s": 62, "duration_s": 220});
        assert_eq!(describe_playing(&v), "Spotify, playing: Song by Band (Record), 1:02 of 3:40");
        assert_eq!(describe_playing(&json!({"playing": false})), "nothing is playing");
        assert_eq!(describe_playing(&json!({"title": "Clip", "playing": false})), "an app, paused: Clip");
    }

    #[test]
    fn context_leaves_out_what_is_missing() {
        let v = json!({"app": "Safari", "app_id": "com.apple.Safari", "page": {"error": "not_allowed"}, "accessibility": "not_allowed"});
        let d = describe_context(&v);
        assert!(d["window"].is_null());
        assert!(d["note"].as_str().unwrap().contains("Accessibility"));
        assert!(d["page"]["note"].as_str().unwrap().contains("Automation"));
    }

    #[test]
    fn elements_read_as_lines_and_are_remembered() {
        let v = json!({"app": "Safari", "window": "Settings", "elements": [
            {"id": 1, "role": "button", "label": "Save", "frame": [10, 20, 60, 24]},
            {"id": 2, "role": "text field", "label": "", "frame": [10, 60, 200, 22], "enabled": false},
        ]});
        let text = describe_elements(&v);
        assert!(text.contains("1 button \"Save\" at 10,20 size 60x24"));
        assert!(text.contains("2 text field \"\" (disabled)"));
        assert_eq!(frame_of(&json!([1, 2, 0, 4])), None);
    }

    #[test]
    fn a_box_waits_for_its_end() {
        let drawn = std::sync::Arc::new(Mutex::new(Vec::new()));
        let seen = drawn.clone();
        set_box_drawer(Box::new(move |shown| seen.lock().unwrap().push(shown.is_some())));
        // Taken away while waited on: the guide hears it stopped.
        let first = point([10.0, 10.0, 40.0, 20.0], "Here", 30).unwrap();
        thread::spawn(clear_point);
        assert_eq!(wait_point(first), Gone::Stopped);
        // Its time runs out.
        let second = point([10.0, 10.0, 40.0, 20.0], "Here", 0).unwrap();
        assert_eq!(wait_point(second), Gone::Time);
        // A new box ends the one before.
        let third = point([10.0, 10.0, 40.0, 20.0], "", 30).unwrap();
        point([0.0, 0.0, 5.0, 5.0], "", 30).unwrap();
        assert_eq!(wait_point(third), Gone::Stopped);
        clear_point();
        assert!(drawn.lock().unwrap().contains(&true) && drawn.lock().unwrap().last() == Some(&false));
    }

    #[test]
    fn the_answer_is_the_last_json_line() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", r#"echo '{"event":"x"}'; echo '{"title":"T"}'"#]);
        assert_eq!(run_json(cmd, Duration::from_secs(5)).unwrap()["title"], "T");
        let mut slow = Command::new("/bin/sh");
        slow.args(["-c", "sleep 5"]);
        assert!(run_json(slow, Duration::from_millis(200)).unwrap_err().contains("too long"));
    }
}
