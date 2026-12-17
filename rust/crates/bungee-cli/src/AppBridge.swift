import AppKit
import ApplicationServices
import Darwin

private typealias Report = [String: Any]
private func blocked(_ reason: String, code: Int = 3) -> Report {
    ["status": "blocked", "error": reason, "exit_code": code, "return_sent": false]
}

private func unlocked() -> Bool {
    guard let session = CGSessionCopyCurrentDictionary() as? [String: Any] else { return false }
    return (session["CGSSessionScreenIsLocked"] as? Bool) != true &&
        (session["kCGSSessionOnConsoleKey"] as? Bool) == true
}

private func attribute(_ element: AXUIElement, _ key: String) -> CFTypeRef? {
    var value: CFTypeRef?
    guard AXUIElementCopyAttributeValue(element, key as CFString, &value) == .success else { return nil }
    return value
}

private func label(_ element: AXUIElement, _ key: String) -> String? {
    attribute(element, key) as? String
}

private func descendants(_ node: AXUIElement, depth: Int = 0) -> [AXUIElement] {
    guard depth < 15 else { return [] }
    let children = attribute(node, kAXChildrenAttribute) as? [AXUIElement] ?? []
    return [node] + children.prefix(100).flatMap { descendants($0, depth: depth + 1) }
}

private struct Composer {
    let app: NSRunningApplication
    let root: AXUIElement

    init(_ application: NSRunningApplication) {
        app = application
        root = AXUIElementCreateApplication(app.processIdentifier)
        AXUIElementSetMessagingTimeout(root, 1)
    }

    func menu(_ title: String) -> AXUIElement? {
        guard let bar = attribute(root, kAXMenuBarAttribute), CFGetTypeID(bar) == AXUIElementGetTypeID() else { return nil }
        return descendants(bar as! AXUIElement).first {
            label($0, kAXRoleAttribute) == kAXMenuItemRole && label($0, kAXTitleAttribute) == title
        }
    }

    var visible: [AXUIElement] {
        let windows = attribute(root, kAXWindowsAttribute) as? [AXUIElement] ?? []
        return windows.flatMap { descendants($0) }
    }

    var working: Bool { visible.contains { label($0, kAXDescriptionAttribute) == "Working" } }

    var isBusy: Bool? {
        guard let stop = menu("Stop Skydive"), let enabled = attribute(stop, kAXEnabledAttribute) as? Bool else { return nil }
        return enabled || working
    }

    var fields: [AXUIElement] {
        visible.filter { label($0, kAXRoleAttribute) == kAXTextAreaRole && label($0, kAXDescriptionAttribute) == "Instructions" }
    }

    func focusMatches(_ field: AXUIElement) -> Bool {
        guard !app.isTerminated, NSWorkspace.shared.frontmostApplication?.processIdentifier == app.processIdentifier,
              let focus = attribute(root, kAXFocusedUIElementAttribute), CFEqual(focus, field),
              (attribute(field, kAXFocusedAttribute) as? Bool) == true,
              (attribute(field, kAXEnabledAttribute) as? Bool) != false else { return false }
        return true
    }

    func prepare() -> AXUIElement? {
        if fields.isEmpty {
            guard let show = menu("Show Composer"), (attribute(show, kAXEnabledAttribute) as? Bool) == true,
                  AXUIElementPerformAction(show, kAXPressAction as CFString) == .success else { return nil }
        }
        if let field = fields.first, !focusMatches(field) {
            _ = app.activate(options: [])
            _ = AXUIElementSetAttributeValue(field, kAXFocusedAttribute as CFString, kCFBooleanTrue)
        }
        for _ in 0..<20 {
            let all = fields
            if all.count == 1, let field = all.first, focusMatches(field) { return field }
            RunLoop.current.run(until: Date(timeIntervalSinceNow: 0.1))
        }
        return nil
    }

    // Direct events only to the verified composer process. Never use the clipboard or a global keystroke.
    func key(_ code: CGKeyCode, text: String = "") -> Bool {
        guard let source = CGEventSource(stateID: .combinedSessionState),
              let down = CGEvent(keyboardEventSource: source, virtualKey: code, keyDown: true),
              let up = CGEvent(keyboardEventSource: source, virtualKey: code, keyDown: false) else { return false }
        down.flags = []; up.flags = []
        if !text.isEmpty {
            let units = Array(text.utf16)
            down.keyboardSetUnicodeString(stringLength: units.count, unicodeString: units)
        }
        down.postToPid(app.processIdentifier)
        Thread.sleep(forTimeInterval: 0.025)
        up.postToPid(app.processIdentifier)
        return true
    }

    func ready(_ field: AXUIElement, expected: String) -> Bool {
        guard unlocked(), focusMatches(field), let current = label(field, kAXValueAttribute),
              current.utf8.elementsEqual(expected.utf8),
              CGEventSource.flagsState(.combinedSessionState).intersection([.maskCommand, .maskAlternate, .maskControl, .maskShift]).isEmpty,
              let raw = attribute(field, kAXSelectedTextRangeAttribute), CFGetTypeID(raw) == AXValueGetTypeID() else { return false }
        var selection = CFRange()
        return AXValueGetValue(raw as! AXValue, .cfRange, &selection) && selection.length == 0 && selection.location == current.utf16.count
    }

    func send(_ task: String, matching: Bool, ledger: AppLedger, baseline: Int64) -> Report {
        guard let field = prepare(), let draft = label(field, kAXValueAttribute) else { return blocked("focus_the_skydive_instructions_field") }
        guard isBusy == false, (try? ledger.hasPending()) == false,
              (try? ledger.baseline()) == baseline else { return blocked("busy_or_unknown") }
        if matching {
            guard draft.utf8.elementsEqual(task.utf8) else { return blocked("draft_mismatch") }
        } else {
            guard draft.isEmpty else { return blocked("draft_present") }
            var entered = ""
            var remaining = task[...]
            while !remaining.isEmpty {
                let chunk = String(remaining.prefix(12))
                guard chunk.utf16.count <= 32, ready(field, expected: entered), key(0, text: chunk) else { return blocked("input_interrupted", code: 5) }
                entered += chunk
                remaining = remaining.dropFirst(chunk.count)
                for _ in 0..<12 {
                    Thread.sleep(forTimeInterval: 0.04)
                    if ready(field, expected: entered) { break }
                }
                guard ready(field, expected: entered) else { return blocked("input_not_verified", code: 5) }
            }
        }
        // Stop may briefly be enabled during composition. Only that signal can settle;
        // never wait through a real task, a focus change or a changed draft.
        let failure = submitOnce(check: {
            guard ready(field, expected: task) else { return .stop("focus_or_draft_changed") }
            guard let busy = isBusy else { return .stop("cannot_verify_app_state") }
            if busy && working { return .stop("task_started") }
            guard let pending = try? ledger.hasPending(), let latest = try? ledger.baseline() else {
                return .stop("task_store_unavailable")
            }
            if pending || latest != baseline { return .stop("task_queue_changed") }
            return busy ? .transient : .idle
        }, press: {
            ready(field, expected: task) && key(36)
        })
        if let failure { return blocked(failure, code: 5) }
        // A busy indicator, clearing the draft or Return alone is not a task receipt. Never retry here.
        for _ in 0..<60 {
            Thread.sleep(forTimeInterval: 0.25)
            if let receipt = try? ledger.match(after: baseline, prompt: task) {
                return ["status":"submitted", "task_id":receipt.id, "task_state":receipt.state, "return_sent":true, "exit_code":0]
            }
        }
        return ["status":"unconfirmed", "error":"no_matching_receipt_do_not_resend", "return_sent":true, "exit_code":4]
    }
}

private func execute(_ prompt: String?, _ matching: Bool, _ taskID: Int64, _ saveTo: String?) -> Report {
    guard unlocked() else { return blocked("unlock_mac") }
    guard AXIsProcessTrusted() else { return blocked("accessibility_required_for_launching_host") }
    let apps = NSRunningApplication.runningApplications(withBundleIdentifier: "com.openai.sky.dive")
    guard apps.count == 1, let app = apps.first else { return blocked("expected_one_running_skydive_app") }
    let composer = Composer(app)
    guard let ledger = try? AppLedger(), let baseline = try? ledger.baseline() else { return blocked("task_store_unavailable_or_ambiguous") }
    guard let busy = composer.isBusy else { return blocked("cannot_verify_app_state") }
    guard let pending = try? ledger.hasPending() else { return blocked("cannot_verify_pending_tasks") }
    let fields = composer.fields
    let field = fields.first
    let draft = field.flatMap { label($0, kAXValueAttribute) }
    guard let prompt else {
        guard fields.count <= 1, field == nil || draft != nil else { return blocked("ambiguous_composer") }
        var report: Report = ["status": (busy || pending) ? "busy" : "idle", "exit_code": 0,
                              "last_task_id": baseline, "pending": pending, "composer_visible": field != nil,
                              "focused": field.map(composer.focusMatches) ?? false,
                              "draft_present": draft.map { !$0.isEmpty } as Any? ?? NSNull()]
        if taskID > 0 {
            do {
                guard let receipt = try ledger.lookup(id: taskID) else { return blocked("task_not_found") }
                report["task_id"] = receipt.id
                report["task_state"] = receipt.state
                report["reason"] = receipt.reason as Any? ?? NSNull()
            } catch { return blocked("task_lookup_failed") }
        }
        if let saveTo { report["save_target"] = inspectSaveTarget(saveTo) }
        return report
    }
    guard !busy, !pending, fields.count <= 1 else { return blocked("busy_or_ambiguous") }
    guard matching || draft?.isEmpty != false else { return blocked("draft_present") }
    let lockPath = FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent(".bungee-app-send.lock").path
    let fd = open(lockPath, O_CREAT | O_RDWR | O_NOFOLLOW | O_CLOEXEC, 0o600)
    guard fd >= 0 else { return blocked("send_lock_unavailable") }
    defer { close(fd) }
    guard flock(fd, LOCK_EX | LOCK_NB) == 0 else { return blocked("another_send_in_progress") }
    return composer.send(prompt, matching: matching, ledger: ledger, baseline: baseline)
}

@_cdecl("bungee_app")
public func bungeeApp(_ prompt: UnsafePointer<CChar>?, _ matching: Int32, _ taskID: Int64,
                      _ saveTo: UnsafePointer<CChar>?) -> UnsafeMutablePointer<CChar>? {
    autoreleasepool {
        let report = execute(prompt.map { String(cString: $0) }, matching != 0, taskID, saveTo.map { String(cString: $0) })
        guard let bytes = try? JSONSerialization.data(withJSONObject: report) else { return nil }
        return strdup(String(decoding: bytes, as: UTF8.self))
    }
}

@_cdecl("bungee_app_free")
public func bungeeAppFree(_ result: UnsafeMutablePointer<CChar>?) { free(result) }
