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
//! window shows and where (`yoru-audio elements`), and [`point`] draws a box
//! round one of them (`yoru-audio highlight`): Yoru points, the user acts.

use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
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
    let args: &[&str] = if whole { &["screen", "--whole"] } else { &["screen"] };
    helper_json(args, SCREEN_TIMEOUT)
}

/// What the window the user works in shows (or the whole screen's), each
/// thing with an id [`point`] takes, and where it is.
pub fn elements(whole: bool) -> Result<Value, String> {
    permissions::ask_accessibility();
    permissions::ask_screen();
    let args: &[&str] = if whole { &["elements", "--whole"] } else { &["elements"] };
    let v = helper_json(args, SCREEN_TIMEOUT)?;
    let seen = v["elements"].as_array().map(|list| list.iter().filter_map(|e| Some((e["id"].as_u64()?, frame_of(&e["frame"])?, e["label"].as_str().unwrap_or_default().to_string()))).collect()).unwrap_or_default();
    *SEEN.lock().unwrap() = seen;
    Ok(v)
}

/// The things [`elements`] saw last: id, frame, label.
static SEEN: Mutex<Vec<(u64, [f64; 4], String)>> = Mutex::new(Vec::new());
/// The box on screen now.
static SHOWN: Mutex<Option<Child>> = Mutex::new(None);

fn frame_of(v: &Value) -> Option<[f64; 4]> {
    let n: Vec<f64> = v.as_array()?.iter().filter_map(Value::as_f64).collect();
    (n.len() == 4 && n[2] > 0.0 && n[3] > 0.0).then(|| [n[0], n[1], n[2], n[3]])
}

/// Where the thing `id` of the last [`elements`] is, and what it says.
pub fn seen(id: u64) -> Option<([f64; 4], String)> {
    SEEN.lock().unwrap().iter().find(|(i, ..)| *i == id).map(|(_, f, l)| (*f, l.clone()))
}

/// A box round `frame` (screen points, from the top left) with `label`
/// beside it, over every app, for `seconds` or until the user clicks in it.
/// The one before goes.
pub fn point(frame: [f64; 4], label: &str, seconds: u32) -> Result<(), String> {
    clear_point();
    let mut cmd = Command::new(crate::meetings::helper().map_err(|e| e.to_string())?);
    let frame = frame.iter().map(|n| format!("{n:.0}")).collect::<Vec<_>>().join(",");
    cmd.args(["highlight", "--frame", &frame, "--label", label, "--seconds", &seconds.to_string()]);
    let child = cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().map_err(|e| e.to_string())?;
    *SHOWN.lock().unwrap() = Some(child);
    Ok(())
}

/// Take the box away, if one is shown.
pub fn clear_point() {
    if let Some(mut child) = SHOWN.lock().unwrap().take() {
        // SIGTERM fades it; a box already gone is only reaped.
        if child.try_wait().ok().flatten().is_none() {
            let _ = Command::new("/bin/kill").arg(child.id().to_string()).status();
        }
        let _ = child.wait();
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
    fn the_answer_is_the_last_json_line() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", r#"echo '{"event":"x"}'; echo '{"title":"T"}'"#]);
        assert_eq!(run_json(cmd, Duration::from_secs(5)).unwrap()["title"], "T");
        let mut slow = Command::new("/bin/sh");
        slow.args(["-c", "sleep 5"]);
        assert!(run_json(slow, Duration::from_millis(200)).unwrap_err().contains("too long"));
    }
}
