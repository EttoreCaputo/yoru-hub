//! The Mac's permissions Yoru uses, read and asked by the app itself.
//!
//! They used to be asked by `yoru-audio`, a helper process: macOS showed no
//! prompt for it, and the click that should ask did nothing. Asked from the
//! app's own process, the prompt names Yoru and comes up in front; the
//! helper runs as part of the app, so what is granted here holds for it.
//!
//! The microphone is required (the first run and a gate in the window wait
//! for it); the calendar and the system audio are for meetings; the screen,
//! Accessibility and Automation for the Mac tools (docs/assistant.md, The
//! Mac); Bluetooth for the Pocket; the local network for the board on WiFi.
//! Settings lists them all, so each can be given, asked again or changed.
//!
//! Each permission is `granted`, `denied`, `restricted`, `unknown` (never
//! asked), `unsupported` (not on this system) or `unreadable` (macOS keeps
//! it but says nothing of it: the local network; System Settings only).

/// The app's bundle id, for `tccutil`.
const BUNDLE_ID: &str = "it.bytebusters.yoru.hub";

/// Every permission, in the order Settings shows them.
const KINDS: [&str; 8] = ["microphone", "calendar", "system_audio", "screen", "accessibility", "automation", "bluetooth", "local_network"];

/// Where each permission stands, by name.
pub type Permissions = std::collections::BTreeMap<&'static str, String>;

/// Where each permission stands. Off the main thread: a sync command runs
/// on it, and reading Automation waits on the browsers, so one that hangs
/// froze the whole app, its windows blank.
#[tauri::command]
pub async fn permissions() -> Permissions {
    tauri::async_runtime::spawn_blocking(read_all).await.unwrap_or_default()
}

fn read_all() -> Permissions {
    KINDS.iter().map(|k| (*k, status(k))).collect()
}

/// Ask for one permission and say where it stands after.
///
/// macOS prompts only once per app. A permission turned down (or left in a
/// state that's neither: a record of an older build, a prompt never seen)
/// is forgotten first, so the click brings the prompt back instead of
/// sending the user to a System Settings list Yoru may not be on: macOS
/// lists an app there only once it has answered a prompt, and for the
/// system audio not always then.
#[tauri::command]
pub async fn request_permission(kind: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let before = status(&kind);
        log(&format!("{kind}: {before}, asking (macOS {})", os_version()));
        if before == "granted" || before == "restricted" || before == "unsupported" || before == "unreadable" {
            return Ok(before);
        }
        if before == "denied" {
            reset(&kind);
        }
        ask(&kind)?;
        if status(&kind) == "unknown" {
            log(&format!("{kind}: no answer, forgetting the old one and asking again"));
            reset(&kind);
            ask(&kind)?;
        }
        let after = status(&kind);
        log(&format!("{kind}: now {after}"));
        Ok(after)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// In `yoru.log` at launch: where each permission stands, so a Mac where a
/// prompt never comes up can be told apart from one where it was refused.
pub fn log_state() {
    let p = read_all();
    let all: Vec<String> = p.iter().map(|(k, v)| format!("{k} {v}")).collect();
    log(&format!("macOS {}: {}", os_version(), all.join(", ")));
}

/// System Settings at one permission's page, for a permission turned down.
#[tauri::command]
pub fn open_privacy(kind: String) -> Result<(), String> {
    let pane = match kind.as_str() {
        "microphone" => "Privacy_Microphone",
        "calendar" => "Privacy_Calendars",
        "system_audio" => "Privacy_AudioCapture",
        "screen" => "Privacy_ScreenCapture",
        "accessibility" => "Privacy_Accessibility",
        "automation" => "Privacy_Automation",
        "bluetooth" => "Privacy_Bluetooth",
        "local_network" => "Privacy_LocalNetwork",
        _ => return Err(format!("no permission called {kind}")),
    };
    std::process::Command::new("open")
        .arg(format!("x-apple.systempreferences:com.apple.preference.security?{pane}"))
        .status()
        .map_err(|e| e.to_string())
        .map(|_| ())
}

/// In `yoru.log`: when a prompt doesn't come up, what macOS said.
fn log(line: &str) {
    yoru_core::hostlog::line("permissions", line);
}

/// Forget this app's answer for one permission (only Yoru's, nobody else's).
fn reset(kind: &str) {
    let service = match kind {
        "microphone" => "Microphone",
        "calendar" => "Calendar",
        "system_audio" => "AudioCapture",
        "screen" => "ScreenCapture",
        "accessibility" => "Accessibility",
        "automation" => "AppleEvents",
        "bluetooth" => "BluetoothAlways",
        _ => return,
    };
    match std::process::Command::new("tccutil").args(["reset", service, BUNDLE_ID]).output() {
        Ok(out) if out.status.success() => {}
        Ok(out) => log(&format!("{kind}: tccutil: {}", String::from_utf8_lossy(&out.stderr).trim())),
        Err(e) => log(&format!("{kind}: tccutil: {e}")),
    }
}

/// The macOS version, as `14.2`; empty elsewhere. Read once: the window
/// asks for the permissions every second.
fn os_version() -> &'static str {
    static VERSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    VERSION.get_or_init(|| {
        std::process::Command::new("sw_vers")
            .arg("-productVersion")
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default()
    })
}

#[cfg(target_os = "macos")]
fn status(kind: &str) -> String {
    match kind {
        "microphone" => mac::microphone(),
        "calendar" => mac::calendar(),
        // Core Audio taps and their permission came with macOS 14.2; before,
        // TCC takes the service for an unknown one and says denied.
        "system_audio" if !at_least(os_version(), (14, 2)) => "unsupported",
        "system_audio" => mac::system_audio(),
        "screen" => mac::screen(),
        "accessibility" => mac::accessibility(),
        "automation" => mac::automation(),
        "bluetooth" => mac::bluetooth(),
        // No call says whether it was given; the prompt comes with the first search.
        "local_network" => "unreadable",
        _ => "unsupported",
    }
    .to_string()
}

/// Whether a version like `14.2.1` is at least `(major, minor)`.
#[cfg(target_os = "macos")]
fn at_least(version: &str, (major, minor): (u32, u32)) -> bool {
    let mut parts = version.split('.').map(|p| p.parse::<u32>().unwrap_or(0));
    let (a, b) = (parts.next().unwrap_or(0), parts.next().unwrap_or(0));
    (a, b) >= (major, minor)
}

#[cfg(target_os = "macos")]
fn ask(kind: &str) -> Result<(), String> {
    match kind {
        "microphone" => mac::ask_microphone(),
        "calendar" => mac::ask_calendar(),
        "system_audio" => mac::ask_system_audio(),
        "screen" => mac::ask_screen(),
        "accessibility" => mac::ask_accessibility(),
        "automation" => mac::ask_automation(),
        "bluetooth" => mac::ask_bluetooth(),
        _ => return Err(format!("no permission called {kind}")),
    }
    Ok(())
}

// Elsewhere nothing is asked: the window lets everything through.
#[cfg(not(target_os = "macos"))]
fn status(_kind: &str) -> String {
    "granted".into()
}

#[cfg(not(target_os = "macos"))]
fn ask(_kind: &str) -> Result<(), String> {
    Ok(())
}

#[cfg(target_os = "macos")]
mod mac {
    use std::ffi::{c_char, c_int, c_void};
    use std::sync::mpsc;
    use std::time::Duration;

    /// A prompt left unanswered this long lets the button go; macOS keeps
    /// it up, and the list reads the answer when it comes.
    const WAIT: Duration = Duration::from_secs(120);

    use block2::RcBlock;
    use objc2::runtime::Bool;
    use objc2_av_foundation::{AVAuthorizationStatus, AVCaptureDevice, AVMediaTypeAudio};
    use objc2_event_kit::{EKAuthorizationStatus, EKEntityType, EKEventStore};
    use objc2_foundation::{NSError, NSString};

    fn av_name(status: AVAuthorizationStatus) -> &'static str {
        match status {
            AVAuthorizationStatus::Authorized => "granted",
            AVAuthorizationStatus::Denied => "denied",
            AVAuthorizationStatus::Restricted => "restricted",
            _ => "unknown",
        }
    }

    pub fn microphone() -> &'static str {
        let Some(audio) = (unsafe { AVMediaTypeAudio }) else { return "unsupported" };
        av_name(unsafe { AVCaptureDevice::authorizationStatusForMediaType(audio) })
    }

    /// Blocks until the user answers macOS's prompt.
    pub fn ask_microphone() {
        let Some(audio) = (unsafe { AVMediaTypeAudio }) else { return };
        let (tx, rx) = mpsc::channel();
        let done = RcBlock::new(move |_: Bool| {
            let _ = tx.send(());
        });
        unsafe { AVCaptureDevice::requestAccessForMediaType_completionHandler(audio, &done) };
        let _ = rx.recv_timeout(WAIT);
    }

    pub fn calendar() -> &'static str {
        match unsafe { EKEventStore::authorizationStatusForEntityType(EKEntityType::Event) } {
            EKAuthorizationStatus::FullAccess => "granted",
            // Write-only access can't read when a meeting starts.
            EKAuthorizationStatus::Denied | EKAuthorizationStatus::WriteOnly => "denied",
            EKAuthorizationStatus::Restricted => "restricted",
            _ => "unknown",
        }
    }

    pub fn ask_calendar() {
        let store = unsafe { EKEventStore::new() };
        let (tx, rx) = mpsc::channel();
        let done = RcBlock::new(move |_: Bool, _: *mut NSError| {
            let _ = tx.send(());
        });
        unsafe { store.requestFullAccessToEventsWithCompletion(RcBlock::as_ptr(&done)) };
        let _ = rx.recv_timeout(WAIT);
    }

    // The system audio (Core Audio taps) has no public call to read or ask
    // for its permission; the TCC framework's own does both, as Apple's
    // sample code for taps and the apps built on it do. Looked up at run
    // time: if a later macOS drops it, the permission reads as unsupported
    // and the tap asks for it the first time a meeting is recorded.
    type Preflight = unsafe extern "C" fn(*const c_void, *const c_void) -> c_int;
    type Request = unsafe extern "C" fn(*const c_void, *const c_void, *const c_void);

    const SERVICE: &str = "kTCCServiceAudioCapture";

    fn tcc(symbol: &[u8]) -> Option<*mut c_void> {
        unsafe {
            let lib = libc::dlopen(c"/System/Library/PrivateFrameworks/TCC.framework/Versions/A/TCC".as_ptr(), libc::RTLD_NOW);
            if lib.is_null() {
                return None;
            }
            let f = libc::dlsym(lib, symbol.as_ptr() as *const c_char);
            (!f.is_null()).then_some(f)
        }
    }

    pub fn system_audio() -> &'static str {
        let Some(f) = tcc(b"TCCAccessPreflight\0") else { return "unsupported" };
        let preflight: Preflight = unsafe { std::mem::transmute(f) };
        let service = NSString::from_str(SERVICE);
        // 0 granted, 1 denied, 2 never asked.
        match unsafe { preflight(&*service as *const NSString as *const c_void, std::ptr::null()) } {
            0 => "granted",
            1 => "denied",
            _ => "unknown",
        }
    }

    pub fn ask_system_audio() {
        let Some(f) = tcc(b"TCCAccessRequest\0") else { return };
        let request: Request = unsafe { std::mem::transmute(f) };
        let service = NSString::from_str(SERVICE);
        let (tx, rx) = mpsc::channel();
        let done = RcBlock::new(move |_: Bool| {
            let _ = tx.send(());
        });
        unsafe { request(&*service as *const NSString as *const c_void, std::ptr::null(), RcBlock::as_ptr(&done) as *const c_void) };
        let _ = rx.recv_timeout(WAIT);
    }

    // The screen (Screen Recording), for `mac_screen`. macOS says only
    // whether it's given: not given reads as never asked, so the button asks.
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGPreflightScreenCaptureAccess() -> bool;
        fn CGRequestScreenCaptureAccess() -> bool;
    }

    pub fn screen() -> &'static str {
        if unsafe { CGPreflightScreenCaptureAccess() } { "granted" } else { "unknown" }
    }

    /// Adds Yoru to System Settings' list and says where to turn him on.
    pub fn ask_screen() {
        unsafe { CGRequestScreenCaptureAccess() };
    }

    // Accessibility, for the window's title and the selected text.
    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        static kAXTrustedCheckOptionPrompt: *const c_void;
        fn AXIsProcessTrusted() -> bool;
        fn AXIsProcessTrustedWithOptions(options: *const c_void) -> bool;
    }

    #[link(name = "CoreServices", kind = "framework")]
    unsafe extern "C" {
        fn AECreateDesc(kind: u32, data: *const c_void, size: isize, result: *mut AeDesc) -> i16;
        fn AEDisposeDesc(desc: *mut AeDesc) -> i16;
        fn AEDeterminePermissionToAutomateTarget(target: *const AeDesc, class: u32, id: u32, ask: bool) -> i32;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFBooleanTrue: *const c_void;
        static kCFTypeDictionaryKeyCallBacks: c_void;
        static kCFTypeDictionaryValueCallBacks: c_void;
        fn CFDictionaryCreate(allocator: *const c_void, keys: *const *const c_void, values: *const *const c_void, count: isize, key_cb: *const c_void, value_cb: *const c_void) -> *const c_void;
        fn CFRelease(cf: *const c_void);
    }

    pub fn accessibility() -> &'static str {
        if unsafe { AXIsProcessTrusted() } { "granted" } else { "unknown" }
    }

    /// macOS's alert, which sends the user to System Settings' list.
    pub fn ask_accessibility() {
        unsafe {
            let (key, value) = (kAXTrustedCheckOptionPrompt, kCFBooleanTrue);
            let options = CFDictionaryCreate(std::ptr::null(), &key, &value, 1, &kCFTypeDictionaryKeyCallBacks as *const c_void, &kCFTypeDictionaryValueCallBacks as *const c_void);
            AXIsProcessTrustedWithOptions(options);
            CFRelease(options);
        }
    }

    // Automation: one permission per app Yoru scripts (the browsers and
    // Spotify, core/src/mac.rs), and macOS can tell or ask only while that
    // app runs. The row reads the running ones: any turned down is denied.
    const TARGETS: [&str; 9] = [
        "com.apple.Safari", "com.google.Chrome", "com.brave.Browser", "com.microsoft.edgemac", "company.thebrowser.Browser",
        "com.vivaldi.Vivaldi", "com.operasoftware.Opera", "com.apple.SafariTechnologyPreview", "com.spotify.client",
    ];
    const TYPE_BUNDLE_ID: u32 = u32::from_be_bytes(*b"bund");
    const WILDCARD: u32 = u32::from_be_bytes(*b"****");
    const NOT_PERMITTED: i32 = -1743;
    const WOULD_ASK: i32 = -1744;

    #[repr(C)]
    struct AeDesc {
        kind: u32,
        data: *mut c_void,
    }

    /// Whether Yoru may script `bundle`: None when it doesn't run.
    fn automate(bundle: &str, ask: bool) -> Option<i32> {
        let mut desc = AeDesc { kind: 0, data: std::ptr::null_mut() };
        unsafe {
            if AECreateDesc(TYPE_BUNDLE_ID, bundle.as_ptr() as *const c_void, bundle.len() as isize, &mut desc) != 0 {
                return None;
            }
            let answer = AEDeterminePermissionToAutomateTarget(&desc, WILDCARD, WILDCARD, ask);
            AEDisposeDesc(&mut desc);
            // -600: the app doesn't run.
            (answer != -600).then_some(answer)
        }
    }

    /// The last answer, while a read that hangs hasn't come back.
    static AUTOMATION: std::sync::Mutex<&'static str> = std::sync::Mutex::new("unknown");
    static READING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    /// macOS asks each running app, and one that doesn't answer (a browser
    /// that hangs) makes the call wait for good: the read runs on a thread of
    /// its own, one at a time, and after two seconds the last answer stands.
    pub fn automation() -> &'static str {
        use std::sync::atomic::Ordering;
        let (tx, rx) = mpsc::channel();
        if !READING.swap(true, Ordering::AcqRel) {
            std::thread::spawn(move || {
                let answer = read_automation();
                *AUTOMATION.lock().unwrap() = answer;
                READING.store(false, Ordering::Release);
                let _ = tx.send(answer);
            });
        }
        rx.recv_timeout(Duration::from_secs(2)).unwrap_or_else(|_| *AUTOMATION.lock().unwrap())
    }

    fn read_automation() -> &'static str {
        let answers: Vec<i32> = TARGETS.iter().filter_map(|t| automate(t, false)).collect();
        if answers.contains(&NOT_PERMITTED) {
            "denied"
        } else if answers.contains(&0) {
            "granted"
        } else {
            "unknown"
        }
    }

    /// macOS's prompt for each running app not decided yet; with none of
    /// them running, System Settings' list (the app must run to be asked).
    pub fn ask_automation() {
        let open: Vec<&str> = TARGETS.iter().copied().filter(|t| matches!(automate(t, false), Some(WOULD_ASK))).collect();
        if open.is_empty() {
            let _ = super::open_privacy("automation".into());
        }
        for target in open {
            automate(target, true);
        }
    }

    // Bluetooth, for the Pocket recorder. CBManager's class answers without
    // a manager; making one brings the prompt.
    fn core_bluetooth() -> Option<&'static objc2::runtime::AnyClass> {
        unsafe { libc::dlopen(c"/System/Library/Frameworks/CoreBluetooth.framework/CoreBluetooth".as_ptr(), libc::RTLD_NOW) };
        objc2::runtime::AnyClass::get(c"CBCentralManager")
    }

    pub fn bluetooth() -> &'static str {
        let Some(class) = core_bluetooth() else { return "unsupported" };
        // CBManagerAuthorization: not determined, restricted, denied, allowed always.
        let state: isize = unsafe { objc2::msg_send![class, authorization] };
        match state {
            3 => "granted",
            2 => "denied",
            1 => "restricted",
            _ => "unknown",
        }
    }

    pub fn ask_bluetooth() {
        let Some(class) = core_bluetooth() else { return };
        unsafe {
            let manager: *mut objc2::runtime::AnyObject = objc2::msg_send![class, alloc];
            let manager: *mut objc2::runtime::AnyObject = objc2::msg_send![manager, init];
            // Kept until answered: dropped, it takes the prompt with it.
            for _ in 0..(WAIT.as_millis() / 250) {
                std::thread::sleep(Duration::from_millis(250));
                if bluetooth() != "unknown" {
                    break;
                }
            }
            let _: () = objc2::msg_send![manager, release];
        }
    }
}
