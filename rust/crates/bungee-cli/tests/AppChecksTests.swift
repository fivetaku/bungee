import Foundation

@main
struct AppChecksTests {
    static func main() throws {
        func check(_ samples: [SubmissionCheck], _ expected: String?, _ sends: Int, keyOK: Bool = true) {
            var index = 0, keys = 0
            let problem = submitOnce(check: {
                defer { index += 1 }
                return samples[min(index, samples.count - 1)]
            }, press: { keys += 1; return keyOK }, pause: {})
            precondition(problem == expected && keys == sends, "unexpected Return or status")
            if expected == nil { precondition(index == samples.count, "must wait for consecutive idle states") }
        }
        check([.idle, .idle], nil, 1)
        check(Array(repeating: .transient, count: 15) + [.idle, .idle], nil, 1)
        check([.idle, .transient, .idle, .idle], nil, 1)
        check([.transient], "composer_not_settled", 0)
        check([.idle, .idle], "return_not_sent", 1, keyOK: false)
        for reason in ["focus_or_draft_changed", "task_started", "task_queue_changed", "task_store_unavailable", "cannot_verify_app_state"] {
            check([.transient, .idle, .stop(reason), .idle], reason, 0)
        }
        let fm = FileManager.default
        let dir = fm.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try fm.createDirectory(at: dir, withIntermediateDirectories: false)
        defer { try? fm.removeItem(at: dir) }
        let file = dir.appendingPathComponent("부산 여행.pptx")
        precondition(inspectSaveTarget(file.path)["available"] as? Bool == true)
        precondition(!fm.fileExists(atPath: file.path))
        try Data().write(to: file)
        precondition(inspectSaveTarget(file.path)["available"] as? Bool == false)
        let cloud = dir.appendingPathComponent("CloudStorage")
        try fm.createDirectory(at: cloud, withIntermediateDirectories: false)
        let alias = dir.appendingPathComponent("alias")
        try fm.createSymbolicLink(at: alias, withDestinationURL: cloud)
        precondition(inspectSaveTarget(alias.appendingPathComponent("a").path)["local"] as? Bool == false)
        let dangling = dir.appendingPathComponent("dangling")
        try fm.createSymbolicLink(at: dangling, withDestinationURL: dir.appendingPathComponent("absent"))
        precondition(inspectSaveTarget(dangling.path)["available"] as? Bool == false)
        precondition(inspectSaveTarget(dir.appendingPathComponent("absent/file.pptx").path)["available"] as? Bool == false)
        print("submit gate: 10 passed; save target: 6 passed")
    }
}
