// What the user is doing on the Mac, read only when they ask Yoru
// (docs/assistant.md, The Mac): the app in front and its window, the page a
// browser shows, the text selected, Spotify's track, and the screen's text.
// Each answers as one JSON object on stdout. The permissions are Yoru's,
// which started this helper: Accessibility for the window and the selection
// and Screen Recording for the screen (asked by Yoru Hub itself,
// core/src/mac.rs), Automation for the browser and Spotify (macOS asks the
// first time a script reaches each app).

import AppKit
import ApplicationServices
import ScreenCaptureKit
import Vision

/// Browsers whose front tab AppleScript can read: Safari's dialect, and
/// the Chromium one the others share.
private let safari: Set<String> = ["com.apple.Safari", "com.apple.SafariTechnologyPreview"]
private let chromium: Set<String> = [
    "com.google.Chrome", "com.google.Chrome.beta", "com.brave.Browser", "com.microsoft.edgemac",
    "company.thebrowser.Browser", "com.vivaldi.Vivaldi", "com.operasoftware.Opera",
]

private struct ScriptError: Error {
    let reason: String
}

/// Run an AppleScript; its result as a list of strings, or the error.
private func appleScript(_ source: String) -> Result<[String], ScriptError> {
    var error: NSDictionary?
    guard let result = NSAppleScript(source: source)?.executeAndReturnError(&error) else {
        let number = error?[NSAppleScript.errorNumber] as? Int ?? 0
        // -1743: the user said no, or hasn't been asked yet and can't be.
        return .failure(ScriptError(reason: number == -1743 ? "not_allowed" : (error?[NSAppleScript.errorMessage] as? String ?? "failed")))
    }
    guard result.numberOfItems > 0 else { return .success([result.stringValue ?? ""]) }
    return .success((1...result.numberOfItems).map { result.atIndex($0)?.stringValue ?? "" })
}

private func axValue(_ element: AXUIElement, _ attribute: String) -> AnyObject? {
    var value: AnyObject?
    return AXUIElementCopyAttributeValue(element, attribute as CFString, &value) == .success ? value : nil
}

/// The front tab of a browser: its address and title.
private func browserPage(_ bundle: String) -> [String: Any]? {
    let script: String
    if safari.contains(bundle) {
        script = "tell application id \"\(bundle)\" to return {URL, name} of front document"
    } else if chromium.contains(bundle) {
        script = "tell application id \"\(bundle)\" to return {URL, title} of active tab of front window"
    } else {
        return nil
    }
    switch appleScript(script) {
    case .success(let items) where items.count == 2: return ["url": items[0], "title": items[1]]
    case .success: return nil
    case .failure(let error): return ["error": error.reason]
    }
}

/// `yoru-audio context`: the app the user works in (the one in front, or
/// the one under Yoru's window when they typed to it), its window's title, the text
/// selected in it and the browser's page, as far as Yoru is allowed.
func macContext() {
    guard let app = workingApp() else {
        emit(["error": "no app in front"])
        return
    }
    var out: [String: Any] = ["app": app.localizedName ?? "", "app_id": app.bundleIdentifier ?? ""]
    // Yoru Hub asks for it (macOS shows no prompt for a helper); until
    // allowed, no title or selection.
    if AXIsProcessTrusted() {
        let element = AXUIElementCreateApplication(app.processIdentifier)
        if let window = axValue(element, kAXFocusedWindowAttribute) {
            out["window"] = axValue(window as! AXUIElement, kAXTitleAttribute) as? String
        }
        if let focused = axValue(element, kAXFocusedUIElementAttribute),
           let selected = axValue(focused as! AXUIElement, kAXSelectedTextAttribute) as? String,
           !selected.isEmpty {
            out["selected_text"] = String(selected.prefix(4000))
        }
    } else {
        out["accessibility"] = "not_allowed"
    }
    if let id = app.bundleIdentifier, let page = browserPage(id) {
        out["page"] = page
    }
    emit(out)
}

/// `yoru-audio spotify`: Spotify's track through its AppleScript, for when
/// MediaRemote can't be read. Spotify isn't started when it isn't running.
func spotifyTrack() {
    guard NSRunningApplication.runningApplications(withBundleIdentifier: "com.spotify.client").first != nil else {
        emit(["playing": false, "running": false])
        return
    }
    let script = """
    tell application id "com.spotify.client"
        set t to current track
        return {name of t, artist of t, album of t, (duration of t) as string, (player position) as string, (player state) as string}
    end tell
    """
    switch appleScript(script) {
    case .success(let items) where items.count == 6:
        var out: [String: Any] = ["app": "Spotify", "app_id": "com.spotify.client", "title": items[0], "artist": items[1], "album": items[2], "playing": items[5] == "playing"]
        if let ms = Double(items[3]) { out["duration_s"] = (ms / 1000).rounded() }
        if let s = Double(items[4].replacingOccurrences(of: ",", with: ".")) { out["position_s"] = s.rounded() }
        emit(out)
    case .success: emit(["playing": false])
    case .failure(let error): emit(["error": error.reason])
    }
}

/// The text in an image, on the device, top to bottom.
private func recognizeText(_ image: CGImage) throws -> String {
    let request = VNRecognizeTextRequest()
    request.recognitionLevel = .accurate
    request.usesLanguageCorrection = true
    request.automaticallyDetectsLanguage = true
    try VNImageRequestHandler(cgImage: image).perform([request])
    let lines = (request.results ?? [])
        .sorted { a, b in
            // Same line when their middles are close: left to right; else top first.
            abs(a.boundingBox.midY - b.boundingBox.midY) < 0.01 ? a.boundingBox.minX < b.boundingBox.minX : a.boundingBox.midY > b.boundingBox.midY
        }
        .compactMap { $0.topCandidates(1).first?.string }
    return lines.joined(separator: "\n")
}

/// The picture a read was made from, for Yoru Hub's chat: what Yoru saw.
/// A JPEG at most `shotWidth` pixels wide; nothing leaves the Mac.
private let shotWidth = 1600

func saveShot(_ image: CGImage, to path: String) {
    let scale = min(1, CGFloat(shotWidth) / CGFloat(image.width))
    let size = NSSize(width: (CGFloat(image.width) * scale).rounded(), height: (CGFloat(image.height) * scale).rounded())
    guard let rep = NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: Int(size.width), pixelsHigh: Int(size.height), bitsPerSample: 8, samplesPerPixel: 4,
                                     hasAlpha: true, isPlanar: false, colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0) else { return }
    NSGraphicsContext.saveGraphicsState()
    NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)
    NSGraphicsContext.current?.imageInterpolation = .high
    NSImage(cgImage: image, size: .zero).draw(in: NSRect(origin: .zero, size: size))
    NSGraphicsContext.restoreGraphicsState()
    guard let data = rep.representation(using: .jpeg, properties: [.compressionFactor: 0.72]) else { return }
    try? data.write(to: URL(fileURLWithPath: path))
}

/// Characters of the screen's text sent back: a full page of code or mail.
private let screenChars = 12_000

/// `yoru-audio screen [--whole]`: the text on the front window (or the
/// whole main screen), read on the device. Nothing is saved.
func screenText(whole: Bool, shot: String? = nil) async throws {
    // Yoru Hub asks for it first: macOS shows no prompt for a helper.
    guard CGPreflightScreenCaptureAccess() else {
        emit(["error": "not_allowed", "message": "Yoru isn't allowed to record the screen (System Settings, Privacy & Security, Screen & System Audio Recording)"])
        return
    }
    let content = try await SCShareableContent.excludingDesktopWindows(true, onScreenWindowsOnly: true)
    let app = workingApp()
    let config = SCStreamConfiguration()
    config.showsCursor = false
    let filter: SCContentFilter
    var out: [String: Any] = ["app": app?.localizedName ?? ""]
    if !whole, let app, let window = frontWindowOf(content, pid: app.processIdentifier) {
        filter = SCContentFilter(desktopIndependentWindow: window)
        out["window"] = window.title ?? ""
    } else {
        guard let display = content.displays.first(where: { $0.displayID == CGMainDisplayID() }) ?? content.displays.first else {
            emit(["error": "no screen"])
            return
        }
        filter = SCContentFilter(display: display, excludingWindows: [])
        out["whole_screen"] = true
    }
    // At the screen's own pixels: small text reads better.
    let scale = CGFloat(filter.pointPixelScale)
    config.width = Int(filter.contentRect.width * scale)
    config.height = Int(filter.contentRect.height * scale)
    let image = try await SCScreenshotManager.captureImage(contentFilter: filter, configuration: config)
    if let shot { saveShot(image, to: shot) }
    let text = try recognizeText(image)
    out["text"] = String(text.prefix(screenChars))
    if text.count > screenChars { out["cut"] = true }
    emit(out)
}

/// `yoru-audio warm-text`: read a word Yoru draws itself, so the first
/// `screen` after an install doesn't wait. Vision prepares its text model
/// once for each new build of this helper: about a minute on macOS 27.2,
/// half a second after. Needs no permission: nothing is captured.
func warmText() {
    let size = NSSize(width: 240, height: 60)
    let image = NSImage(size: size, flipped: false) { rect in
        NSColor.white.setFill()
        rect.fill()
        ("Yoru" as NSString).draw(at: NSPoint(x: 20, y: 12), withAttributes: [.font: NSFont.systemFont(ofSize: 32), .foregroundColor: NSColor.black])
        return true
    }
    guard let cg = image.cgImage(forProposedRect: nil, context: nil, hints: nil) else { fail("warm-text: no image") }
    do { emit(["text": try recognizeText(cg)]) } catch { fail("\(error)") }
}
