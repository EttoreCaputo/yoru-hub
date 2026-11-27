// Guiding the user on screen (docs/assistant.md, Showing where to click):
// what is in the window they work in and where, and a box drawn round the
// place to click or type. Like Copilot Vision's Highlights, Yoru points and
// the user acts: nothing here clicks or types.
//
//   yoru-audio elements [--whole]
//       The controls (Accessibility) and the text (Vision, on the device) of
//       the window the user works in, or of the whole main screen, each with
//       its frame in screen points (top-left origin), as one JSON object.
//   yoru-audio highlight --frame x,y,w,h [--label text] [--seconds n]
//       A pulsing box round the frame, with the label beside it, over every
//       app; it goes when the user clicks in it, after n seconds (60), or
//       when Yoru Hub stops it.

import AppKit
import ApplicationServices
import ScreenCaptureKit
import Vision

/// Yoru Hub: when its window is in front, the user typed to it, and the
/// app they mean is the one under it.
private let yoruBundle = "it.bytebusters.yoru.hub"

/// The app the user works in: the one in front, or the one under Yoru.
func workingApp() -> NSRunningApplication? {
    let front = NSWorkspace.shared.frontmostApplication
    if let front, front.bundleIdentifier != yoruBundle { return front }
    let ordered = (CGWindowListCopyWindowInfo([.optionOnScreenOnly, .excludeDesktopElements], kCGNullWindowID) as? [[String: Any]]) ?? []
    for window in ordered where (window[kCGWindowLayer as String] as? Int) == 0 {
        guard let pid = window[kCGWindowOwnerPID as String] as? pid_t,
              let app = NSRunningApplication(processIdentifier: pid),
              app.bundleIdentifier != yoruBundle, app.activationPolicy == .regular else { continue }
        return app
    }
    return front
}

// MARK: - What is on screen

/// One thing the user may be told to click, type into or read.
private struct Element {
    var role: String
    var label: String
    var frame: CGRect
    var enabled = true
    var fromText = false
}

/// The roles worth pointing at, as the model reads them.
private let roles: [String: String] = [
    "AXButton": "button", "AXTextField": "text field", "AXTextArea": "text area", "AXSearchField": "search field",
    "AXCheckBox": "checkbox", "AXRadioButton": "radio button", "AXPopUpButton": "pop-up menu", "AXMenuButton": "menu button",
    "AXComboBox": "combo box", "AXSlider": "slider", "AXLink": "link", "AXMenuItem": "menu item", "AXMenuBarItem": "menu",
    "AXTab": "tab", "AXRadioGroup": "tabs", "AXDisclosureTriangle": "disclosure", "AXIncrementor": "stepper",
    "AXSwitch": "switch", "AXToggle": "switch", "AXCell": "cell", "AXRow": "row", "AXStaticText": "text", "AXImage": "image",
    "AXHeading": "heading", "AXColorWell": "color well", "AXSegmentedControl": "segmented control", "AXDateField": "date field",
]
/// Roles kept even without a label: the user types into them.
private let inputs: Set<String> = ["AXTextField", "AXTextArea", "AXSearchField", "AXComboBox"]
/// Enough for a busy window; more only costs the model tokens.
private let maxElements = 260
private let maxVisited = 6000
/// A busy or hung app answers Accessibility slowly; the walk stops here and
/// keeps what it found, rather than leaving the user waiting.
private let walkBudget: TimeInterval = 4
/// Each Accessibility call to the app waits this long at most (6 s by default).
private let axCallTimeout: Float = 0.5

private func axString(_ element: AXUIElement, _ attribute: String) -> String? {
    var value: AnyObject?
    guard AXUIElementCopyAttributeValue(element, attribute as CFString, &value) == .success else { return nil }
    if let s = value as? String { return s.trimmingCharacters(in: .whitespacesAndNewlines) }
    if let n = value as? NSNumber, attribute == kAXValueAttribute { return n.stringValue }
    return nil
}

private func axFrame(_ element: AXUIElement) -> CGRect? {
    var position: AnyObject?
    var size: AnyObject?
    guard AXUIElementCopyAttributeValue(element, kAXPositionAttribute as CFString, &position) == .success,
          AXUIElementCopyAttributeValue(element, kAXSizeAttribute as CFString, &size) == .success else { return nil }
    var point = CGPoint.zero
    var extent = CGSize.zero
    guard AXValueGetValue(position as! AXValue, .cgPoint, &point), AXValueGetValue(size as! AXValue, .cgSize, &extent) else { return nil }
    return CGRect(origin: point, size: extent)
}

private func axChildren(_ element: AXUIElement) -> [AXUIElement] {
    var value: AnyObject?
    guard AXUIElementCopyAttributeValue(element, kAXChildrenAttribute as CFString, &value) == .success else { return [] }
    return value as? [AXUIElement] ?? []
}

/// What an element says it is: its title, else its description, its
/// value, its placeholder or its help.
private func label(_ element: AXUIElement, role: String) -> String {
    let candidates = [kAXTitleAttribute, kAXDescriptionAttribute, role == "AXStaticText" || role == "AXHeading" || inputs.contains(role) ? kAXValueAttribute : "", kAXPlaceholderValueAttribute, kAXHelpAttribute]
    for attribute in candidates where !attribute.isEmpty {
        if let s = axString(element, attribute), !s.isEmpty { return String(s.prefix(120)) }
    }
    return ""
}

/// The window's controls, in the order Accessibility gives them, within `bounds`.
private func accessibilityElements(_ app: NSRunningApplication, bounds: CGRect) -> [Element] {
    let root = AXUIElementCreateApplication(app.processIdentifier)
    AXUIElementSetMessagingTimeout(root, axCallTimeout)
    // Chrome and Electron apps build their web content's tree only for a
    // screen reader; this says one is there.
    AXUIElementSetAttributeValue(root, "AXManualAccessibility" as CFString, kCFBooleanTrue)
    var starts: [AXUIElement] = []
    var value: AnyObject?
    if AXUIElementCopyAttributeValue(root, kAXFocusedWindowAttribute as CFString, &value) == .success, let window = value {
        starts.append(window as! AXUIElement)
    }
    // The menu bar's menus too: "open the File menu".
    if AXUIElementCopyAttributeValue(root, kAXMenuBarAttribute as CFString, &value) == .success, let bar = value {
        starts.append(bar as! AXUIElement)
    }
    var found: [Element] = []
    var queue = starts
    var visited = 0
    let deadline = Date().addingTimeInterval(walkBudget)
    while !queue.isEmpty, visited < maxVisited, found.count < maxElements * 2, Date() < deadline {
        let element = queue.removeFirst()
        visited += 1
        let role = axString(element, kAXRoleAttribute) ?? ""
        let subrole = axString(element, kAXSubroleAttribute) ?? ""
        let kind = roles[subrole] ?? roles[role]
        if let kind, let frame = axFrame(element), frame.width >= 4, frame.height >= 4, frame.intersects(bounds) {
            let text = label(element, role: role)
            if !text.isEmpty || inputs.contains(role) {
                var enabled: AnyObject?
                let off = AXUIElementCopyAttributeValue(element, kAXEnabledAttribute as CFString, &enabled) == .success && (enabled as? Bool) == false
                found.append(Element(role: kind, label: text, frame: frame, enabled: !off))
            }
        }
        // A menu bar's menus are closed but the one the user opened: its
        // items are the next step's.
        var open: AnyObject?
        let opened = role == "AXMenuBarItem" && AXUIElementCopyAttributeValue(element, kAXSelectedAttribute as CFString, &open) == .success && (open as? Bool) == true
        if role != "AXMenuBarItem" || opened { queue.append(contentsOf: axChildren(element)) }
    }
    return found
}

/// The text Vision reads in `image`, each line with its frame in screen
/// points, `area` being where the image is on screen.
private func textElements(_ image: CGImage, area: CGRect) throws -> [Element] {
    let request = VNRecognizeTextRequest()
    request.recognitionLevel = .accurate
    request.usesLanguageCorrection = true
    request.automaticallyDetectsLanguage = true
    try VNImageRequestHandler(cgImage: image).perform([request])
    return (request.results ?? []).compactMap { line in
        guard let text = line.topCandidates(1).first?.string, !text.isEmpty else { return nil }
        // Vision's boxes are 0…1 with the origin at the bottom left.
        let box = line.boundingBox
        let frame = CGRect(x: area.minX + box.minX * area.width, y: area.minY + (1 - box.maxY) * area.height,
                           width: box.width * area.width, height: box.height * area.height)
        return Element(role: "text", label: String(text.prefix(120)), frame: frame, fromText: true)
    }
}

/// A line of text already named by a control that covers it.
private func covered(_ text: Element, by controls: [Element]) -> Bool {
    let middle = CGPoint(x: text.frame.midX, y: text.frame.midY)
    let words = text.label.lowercased()
    return controls.contains { $0.frame.insetBy(dx: -2, dy: -2).contains(middle) && ($0.label.lowercased().contains(words) || words.contains($0.label.lowercased()) && !$0.label.isEmpty) }
}

/// `yoru-audio elements [--whole]`: what the window the user works in shows
/// and where, for Yoru to say where to click.
func screenElements(whole: Bool, shot: String? = nil) async throws {
    let trusted = AXIsProcessTrusted()
    let canCapture = CGPreflightScreenCaptureAccess()
    guard trusted || canCapture else {
        emit(["error": "not_allowed", "message": "Yoru isn't allowed to look at the screen: turn him on in System Settings, Privacy & Security, Accessibility and Screen & System Audio Recording"])
        return
    }
    let app = workingApp()
    let mainBounds = CGDisplayBounds(CGMainDisplayID())
    var out: [String: Any] = ["app": app?.localizedName ?? "", "screen": [mainBounds.width, mainBounds.height]]
    // Each part's time, for Yoru Hub's log: a slow look says which part.
    var times: [String] = []
    var mark = Date()
    func lap(_ what: String) {
        times.append("\(what) \(Int(Date().timeIntervalSince(mark) * 1000)) ms")
        mark = Date()
    }
    var area = mainBounds
    var image: CGImage?
    if canCapture {
        let content = try await SCShareableContent.excludingDesktopWindows(true, onScreenWindowsOnly: true)
        let config = SCStreamConfiguration()
        config.showsCursor = false
        var filter: SCContentFilter?
        if !whole, let app, let window = frontWindowOf(content, pid: app.processIdentifier) {
            filter = SCContentFilter(desktopIndependentWindow: window)
            area = window.frame
            out["window"] = window.title ?? ""
        } else if let display = content.displays.first(where: { $0.displayID == CGMainDisplayID() }) ?? content.displays.first {
            filter = SCContentFilter(display: display, excludingWindows: content.windows.filter { $0.owningApplication?.bundleIdentifier == yoruBundle })
            area = CGDisplayBounds(display.displayID)
            out["whole_screen"] = true
        }
        if let filter {
            let scale = CGFloat(filter.pointPixelScale)
            config.width = Int(filter.contentRect.width * scale)
            config.height = Int(filter.contentRect.height * scale)
            image = try await SCScreenshotManager.captureImage(contentFilter: filter, configuration: config)
            if let image, let shot { saveShot(image, to: shot) }
        }
        lap("capture")
    } else {
        out["screen_recording"] = "not_allowed"
    }
    var controls: [Element] = []
    if trusted, let app {
        let bounds = whole || out["window"] == nil ? mainBounds : area
        controls = accessibilityElements(app, bounds: whole ? mainBounds : bounds.insetBy(dx: 0, dy: -40))
        lap("accessibility")
    } else if !trusted {
        out["accessibility"] = "not_allowed"
    }
    var texts: [Element] = []
    if let image {
        texts = try textElements(image, area: area).filter { !covered($0, by: controls) }
        lap("text")
    }
    // Controls first: they are what gets clicked; then the text around them.
    var all = Array(controls.prefix(maxElements))
    all += texts.prefix(max(0, maxElements - all.count))
    all.sort { abs($0.frame.minY - $1.frame.minY) < 6 ? $0.frame.minX < $1.frame.minX : $0.frame.minY < $1.frame.minY }
    out["frame"] = [area.minX, area.minY, area.width, area.height].map { $0.rounded() }
    out["elements"] = all.enumerated().map { index, e -> [String: Any] in
        var item: [String: Any] = ["id": index + 1, "role": e.role, "label": e.label,
                                   "frame": [e.frame.minX, e.frame.minY, e.frame.width, e.frame.height].map { $0.rounded() }]
        if !e.enabled { item["enabled"] = false }
        if e.fromText { item["ocr"] = true }
        return item
    }
    if controls.count + texts.count > all.count { out["cut"] = true }
    out["times"] = times.joined(separator: ", ")
    emit(out)
}

/// The front window of `pid`, as the window server orders them.
func frontWindowOf(_ content: SCShareableContent, pid: pid_t) -> SCWindow? {
    let ordered = (CGWindowListCopyWindowInfo([.optionOnScreenOnly, .excludeDesktopElements], kCGNullWindowID) as? [[String: Any]]) ?? []
    let ids = ordered.filter { ($0[kCGWindowOwnerPID as String] as? pid_t) == pid && ($0[kCGWindowLayer as String] as? Int) == 0 }
        .compactMap { $0[kCGWindowNumber as String] as? CGWindowID }
    for id in ids {
        if let window = content.windows.first(where: { $0.windowID == id }) { return window }
    }
    return nil
}

// MARK: - The box

/// Bright on light and dark windows alike, with a dark edge for white ones.
private let boxColor = NSColor(srgbRed: 1.0, green: 0.42, blue: 0.0, alpha: 1)

/// Draws the box, its ping and the label; the window it is in takes no clicks.
private final class HighlightView: NSView {
    init(frame: NSRect, box: NSRect, label: String) {
        super.init(frame: frame)
        wantsLayer = true
        let root = layer!
        let rect = box.insetBy(dx: -6, dy: -6)
        let path = CGPath(roundedRect: rect, cornerWidth: 10, cornerHeight: 10, transform: nil)

        // A soft wash inside, so the place stands out even at a glance.
        let fill = CAShapeLayer()
        fill.path = path
        fill.fillColor = boxColor.withAlphaComponent(0.12).cgColor
        root.addSublayer(fill)

        let edge = CAShapeLayer()
        edge.path = path
        edge.fillColor = nil
        edge.strokeColor = NSColor.black.withAlphaComponent(0.55).cgColor
        edge.lineWidth = 8
        root.addSublayer(edge)

        let stroke = CAShapeLayer()
        stroke.path = path
        stroke.fillColor = nil
        stroke.strokeColor = boxColor.cgColor
        stroke.lineWidth = 5
        stroke.shadowColor = boxColor.cgColor
        stroke.shadowRadius = 12
        stroke.shadowOpacity = 0.9
        stroke.shadowOffset = .zero
        root.addSublayer(stroke)
        let breathe = CABasicAnimation(keyPath: "opacity")
        breathe.fromValue = 1
        breathe.toValue = 0.55
        breathe.duration = 0.7
        breathe.autoreverses = true
        breathe.repeatCount = .infinity
        stroke.add(breathe, forKey: "breathe")

        // A ring that grows out of the box and fades: the eye goes to it.
        let ring = CAShapeLayer()
        ring.frame = rect.insetBy(dx: -40, dy: -40)
        ring.path = CGPath(roundedRect: CGRect(x: 40, y: 40, width: rect.width, height: rect.height), cornerWidth: 10, cornerHeight: 10, transform: nil)
        ring.fillColor = nil
        ring.strokeColor = boxColor.cgColor
        ring.lineWidth = 4
        ring.opacity = 0
        root.addSublayer(ring)
        let grow = CABasicAnimation(keyPath: "transform.scale")
        grow.fromValue = 1
        grow.toValue = 1 + 36 / max(rect.width, rect.height, 36)
        let fade = CABasicAnimation(keyPath: "opacity")
        fade.fromValue = 0.9
        fade.toValue = 0
        let ping = CAAnimationGroup()
        ping.animations = [grow, fade]
        ping.duration = 1.4
        ping.repeatCount = .infinity
        ping.timingFunction = CAMediaTimingFunction(name: .easeOut)
        ring.add(ping, forKey: "ping")

        if !label.isEmpty { addLabel(label, near: rect) }
    }

    required init?(coder: NSCoder) { fatalError() }

    /// The label in a bubble above the box, or below it near the top, kept on screen.
    private func addLabel(_ text: String, near rect: NSRect) {
        let field = NSTextField(wrappingLabelWithString: text)
        field.font = .systemFont(ofSize: 16, weight: .semibold)
        field.textColor = .white
        field.preferredMaxLayoutWidth = 320
        let size = field.fittingSize
        let pad = CGSize(width: 14, height: 9)
        var bubble = CGRect(x: rect.minX, y: rect.maxY + 12, width: size.width + pad.width * 2, height: size.height + pad.height * 2)
        if bubble.maxY > bounds.maxY - 8 { bubble.origin.y = rect.minY - 12 - bubble.height }
        bubble.origin.x = min(max(bounds.minX + 8, bubble.minX), bounds.maxX - 8 - bubble.width)
        bubble.origin.y = min(max(bounds.minY + 8, bubble.minY), bounds.maxY - 8 - bubble.height)
        let back = NSView(frame: bubble)
        back.wantsLayer = true
        back.layer?.backgroundColor = boxColor.cgColor
        back.layer?.cornerRadius = 10
        back.layer?.borderColor = NSColor.black.withAlphaComponent(0.35).cgColor
        back.layer?.borderWidth = 1
        back.shadow = NSShadow()
        back.layer?.shadowOpacity = 0.35
        back.layer?.shadowRadius = 8
        back.layer?.shadowOffset = CGSize(width: 0, height: -2)
        field.frame = CGRect(x: pad.width, y: pad.height, width: size.width, height: size.height)
        back.addSubview(field)
        addSubview(back)
    }
}

/// `yoru-audio highlight`: the box round `frame` (screen points, top-left
/// origin) until the user clicks in it, `seconds` pass, or it is stopped.
func highlight(frame: CGRect, label: String, seconds: Double) -> Never {
    let app = NSApplication.shared
    app.setActivationPolicy(.accessory)
    // Cocoa's screens have their origin at the bottom left of the main one.
    let mainHeight = NSScreen.screens.first?.frame.height ?? 0
    let box = NSRect(x: frame.minX, y: mainHeight - frame.maxY, width: frame.width, height: frame.height)
    let screen = NSScreen.screens.first { $0.frame.intersects(box) } ?? NSScreen.main ?? NSScreen.screens[0]
    let window = NSPanel(contentRect: screen.frame, styleMask: [.borderless, .nonactivatingPanel], backing: .buffered, defer: false)
    window.isOpaque = false
    window.backgroundColor = .clear
    window.hasShadow = false
    window.ignoresMouseEvents = true
    window.level = .screenSaver
    window.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary, .stationary, .ignoresCycle]
    let local = box.offsetBy(dx: -screen.frame.minX, dy: -screen.frame.minY)
    window.contentView = HighlightView(frame: NSRect(origin: .zero, size: screen.frame.size), box: local, label: label)
    window.alphaValue = 0
    window.orderFrontRegardless()
    NSAnimationContext.runAnimationGroup { $0.duration = 0.2; window.animator().alphaValue = 1 }

    func finish(_ why: String) -> Never {
        emit(["event": "done", "why": why])
        exit(0)
    }
    // A click in the box: the user did it. Watching clicks elsewhere needs no permission.
    let monitor = NSEvent.addGlobalMonitorForEvents(matching: [.leftMouseDown, .rightMouseDown]) { _ in
        if box.insetBy(dx: -10, dy: -10).contains(NSEvent.mouseLocation) {
            NSAnimationContext.runAnimationGroup({ $0.duration = 0.25; window.animator().alphaValue = 0 }, completionHandler: { finish("clicked") })
        }
    }
    _ = monitor
    DispatchQueue.main.asyncAfter(deadline: .now() + seconds) { finish("time") }
    let term = DispatchSource.makeSignalSource(signal: SIGTERM, queue: .main)
    signal(SIGTERM, SIG_IGN)
    term.setEventHandler { finish("stopped") }
    term.resume()
    emit(["event": "shown"])
    withExtendedLifetime(term) { app.run() }
    exit(0)
}
