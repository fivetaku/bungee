import Foundation
import SQLite3

// Synthetic-DB tests for AppLedger. Build and run:
//   swiftc src/AppReceipt.swift tests/AppReceiptTests.swift -o "$TMPDIR/app_receipt_tests" && "$TMPDIR/app_receipt_tests"

@main
struct AppReceiptTests {
    static var failures = 0

    static func check(_ condition: Bool, _ name: String) {
        if condition { print("ok   \(name)") } else { failures += 1; print("FAIL \(name)") }
    }

    static func throwsError<T>(_ body: () throws -> T) -> Bool {
        do { _ = try body(); return false } catch { return true }
    }

    // True only when the call succeeds and returns nil (try? alone cannot tell the two apart).
    static func cleanNil(_ body: () throws -> AppReceipt?) -> Bool {
        do { return try body() == nil } catch { return false }
    }

    static func makeRoot() -> URL {
        let root = FileManager.default.temporaryDirectory.appendingPathComponent("appreceipt-\(UUID().uuidString)")
        try! FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        return root
    }

    static func makeDB(in root: URL, name: String = "acct", pending: Bool = true, rows: [(Int64, String)]) {
        let dir = root.appendingPathComponent(name)
        try! FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        var handle: OpaquePointer?
        precondition(sqlite3_open(dir.appendingPathComponent("primary.sqlite3").path, &handle) == SQLITE_OK)
        defer { sqlite3_close(handle) }
        exec(handle, "CREATE TABLE tasks (id INTEGER PRIMARY KEY, record BLOB)")
        if pending { exec(handle, "CREATE TABLE pending (id INTEGER PRIMARY KEY)") }
        for (id, json) in rows {
            var stmt: OpaquePointer?
            sqlite3_prepare_v2(handle, "INSERT INTO tasks (id, record) VALUES (?1, ?2)", -1, &stmt, nil)
            sqlite3_bind_int64(stmt, 1, id)
            let data = Array(json.utf8)
            sqlite3_bind_blob(stmt, 2, data, Int32(data.count), unsafeBitCast(-1, to: sqlite3_destructor_type.self))
            precondition(sqlite3_step(stmt) == SQLITE_DONE)
            sqlite3_finalize(stmt)
        }
    }

    static func exec(_ handle: OpaquePointer?, _ sql: String) {
        precondition(sqlite3_exec(handle, sql, nil, nil, nil) == SQLITE_OK)
    }

    static func execOn(_ root: URL, name: String = "acct", _ sql: String) {
        var handle: OpaquePointer?
        sqlite3_open(root.appendingPathComponent(name).appendingPathComponent("primary.sqlite3").path, &handle)
        exec(handle, sql)
        sqlite3_close(handle)
    }

    static func main() {
        // baseline / match / lookup basics
        do {
            let root = makeRoot()
            defer { try? FileManager.default.removeItem(at: root) }
            makeDB(in: root, rows: [
                (1, #"{"request":"old","state":"done","reason":"success"}"#),
                (5, #"{"request":"hello","state":"done","reason":"success"}"#),
                (6, #"{"request":"other","state":"active"}"#),
            ])
            let ledger = try! AppLedger(root: root)
            check((try? ledger.baseline()) == 6, "baseline returns max id")
            let hit = try? ledger.match(after: 1, prompt: "hello")
            check(hit?.id == 5 && hit?.state == "done" && hit?.reason == "success", "match returns id/state/reason")
            check(cleanNil { try ledger.match(after: 5, prompt: "hello") }, "match respects baseline")
            let active = try? ledger.lookup(id: 6)
            check(active?.state == "active" && active?.reason == nil, "lookup active has nil reason")
            check(cleanNil { try ledger.lookup(id: 99) }, "lookup missing id returns nil")
            check((try? ledger.lookup(id: 5))?.reason == "success", "lookup success reason")
        }

        // privacy: unknown state/reason are dropped, never echoed
        do {
            let root = makeRoot()
            defer { try? FileManager.default.removeItem(at: root) }
            makeDB(in: root, rows: [
                (1, #"{"request":"x","state":"done","reason":"secret user text failure"}"#),
                (2, #"{"request":"y","state":"weird-state","reason":"success"}"#),
            ])
            let ledger = try! AppLedger(root: root)
            check((try? ledger.lookup(id: 1))?.reason == nil, "unknown reason dropped")
            check((try? ledger.lookup(id: 2))?.state == "unknown", "unknown state mapped to unknown")
        }

        // top-level request principle
        do {
            let root = makeRoot()
            defer { try? FileManager.default.removeItem(at: root) }
            let nested = #"{"request":{"text":"wrapper","context":{"text":"target"}},"state":"done","reason":"success"}"#
            let history = #"{"request":[{"role":"user","content":"target"},{"role":"user","content":"later"}],"state":"done"}"#
            let part = #"{"request":{"content":[{"text":"target"}]},"state":"done","reason":"success"}"#
            makeDB(in: root, rows: [(1, nested), (2, history), (3, part)])
            let ledger = try! AppLedger(root: root)
            let hit = try? ledger.match(after: 0, prompt: "target")
            check(hit?.id == 3, "only whole-request text matches (nested/history ignored)")
            check((try? ledger.match(after: 0, prompt: "wrapper"))?.id == 1, "top-level text matches even with extra metadata keys")
            check(cleanNil { try ledger.match(after: 0, prompt: "later") }, "text inside a multi-part request is not a match")
        }

        // JSON-string request and exact UTF-8 comparison
        do {
            let root = makeRoot()
            defer { try? FileManager.default.removeItem(at: root) }
            makeDB(in: root, rows: [
                (1, #"{"request":"{\"text\":\"café\"}","state":"done","reason":"success"}"#),
            ])
            let ledger = try! AppLedger(root: root)
            check((try? ledger.match(after: 0, prompt: "caf\u{e9}"))?.id == 1, "JSON-encoded request matches")
            check(cleanNil { try ledger.match(after: 0, prompt: "cafe\u{301}") }, "no Unicode normalization")
            check(cleanNil { try ledger.match(after: 0, prompt: "caf\u{e9} ") }, "no trimming")
        }

        // ambiguity fails closed
        do {
            let root = makeRoot()
            defer { try? FileManager.default.removeItem(at: root) }
            makeDB(in: root, rows: [
                (1, #"{"request":"dup","state":"done","reason":"success"}"#),
                (2, #"{"request":"dup","state":"active"}"#),
            ])
            let ledger = try! AppLedger(root: root)
            check(throwsError { try ledger.match(after: 0, prompt: "dup") }, "duplicate request fails closed")
        }

        // invalid record fails closed
        do {
            let root = makeRoot()
            defer { try? FileManager.default.removeItem(at: root) }
            makeDB(in: root, rows: [(1, "not json")])
            let ledger = try! AppLedger(root: root)
            check(throwsError { try ledger.match(after: 0, prompt: "x") }, "invalid record in match throws")
            check(throwsError { try ledger.lookup(id: 1) }, "invalid record in lookup throws")
        }

        // hasPending
        do {
            let root = makeRoot()
            defer { try? FileManager.default.removeItem(at: root) }
            makeDB(in: root, rows: [])
            let ledger = try! AppLedger(root: root)
            check((try? ledger.hasPending()) == false, "empty pending table is false")
            execOn(root, "INSERT INTO pending (id) VALUES (1)")
            check((try? ledger.hasPending()) == true, "pending row detected")
        }
        do {
            let root = makeRoot()
            defer { try? FileManager.default.removeItem(at: root) }
            makeDB(in: root, pending: false, rows: [])
            let ledger = try! AppLedger(root: root)
            check(throwsError { try ledger.hasPending() }, "missing pending table throws (fail closed)")
        }

        // database ambiguity / replacement
        do {
            let root = makeRoot()
            defer { try? FileManager.default.removeItem(at: root) }
            makeDB(in: root, name: "a", rows: [])
            let ledger = try! AppLedger(root: root)
            makeDB(in: root, name: "b", rows: [])
            check(throwsError { try ledger.baseline() }, "second database fails closed")
        }
        do {
            let root = makeRoot()
            defer { try? FileManager.default.removeItem(at: root) }
            check(throwsError { try AppLedger(root: root) }, "missing database throws")
            makeDB(in: root, name: "a", rows: [])
            makeDB(in: root, name: "b", rows: [])
            check(throwsError { try AppLedger(root: root) }, "ambiguous databases throw at init")
        }
        do {
            let root = makeRoot()
            defer { try? FileManager.default.removeItem(at: root) }
            makeDB(in: root, name: "a", rows: [])
            let ledger = try! AppLedger(root: root)
            try! FileManager.default.removeItem(at: root.appendingPathComponent("a"))
            makeDB(in: root, name: "c", rows: [])
            check(throwsError { try ledger.hasPending() }, "replaced database fails closed")
        }

        print(failures == 0 ? "ALL PASSED" : "\(failures) FAILED")
        exit(failures == 0 ? 0 : 1)
    }
}
