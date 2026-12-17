import Foundation
import Darwin

// Only the pre-Return check may settle. Neither a failed safety check nor a
// missing receipt after Return is a reason to send again.
enum SubmissionCheck: Equatable {
    case idle, transient, stop(String)
}

func submitOnce(check: () -> SubmissionCheck, press: () -> Bool,
                pause: () -> Void = { Thread.sleep(forTimeInterval: 0.2) }) -> String? {
    let deadline = ProcessInfo.processInfo.systemUptime + 8
    var stable = false
    for _ in 0..<40 {
        let observation = check()
        guard ProcessInfo.processInfo.systemUptime < deadline else { break }
        switch observation {
        case .stop(let reason): return reason
        case .transient: stable = false
        case .idle:
            if stable { return press() ? nil : "return_not_sent" }
            stable = true
        }
        pause()
    }
    return "composer_not_settled"
}

// Never create the target as part of preflight. Resolve the parent first,
// including symlinks. An existing file or dangling link is a collision.
func inspectSaveTarget(_ path: String) -> [String: Any] {
    let fm = FileManager.default
    let file = URL(fileURLWithPath: path)
    let parent = file.deletingLastPathComponent().resolvingSymlinksInPath()
    let target = parent.appendingPathComponent(file.lastPathComponent)
    var entry = stat()
    let exists = lstat(target.path, &entry) == 0 || errno != ENOENT
    var directory: ObjCBool = false
    let valid = path.hasPrefix("/") && !path.hasSuffix("/") && ![".", ".."].contains(file.lastPathComponent)
        && fm.fileExists(atPath: parent.path, isDirectory: &directory) && directory.boolValue
    let writable = valid && fm.isWritableFile(atPath: parent.path) && fm.isExecutableFile(atPath: parent.path)
    var local = false
    if valid, let info = try? parent.resourceValues(forKeys: [.volumeIsLocalKey, .isUbiquitousItemKey]) {
        let knownCloud = parent.pathComponents.contains("Mobile Documents") || parent.pathComponents.contains("CloudStorage")
        local = info.volumeIsLocal == true && !knownCloud && info.isUbiquitousItem != true && !fm.isUbiquitousItem(at: parent)
    }
    return ["path":target.path, "exists":exists, "local":local, "writable":writable,
            "available":local && writable && !exists]
}
