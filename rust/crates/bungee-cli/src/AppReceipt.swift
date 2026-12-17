import Foundation
import SQLite3

struct AppReceipt {
    let id: Int64
    let state: String
    // Only known status codes are exposed; anything else is dropped for privacy.
    let reason: String?
}

final class AppLedger {
    private enum LedgerError: Error {
        case missingDatabase, ambiguousDatabase, databaseChanged, unreadableDatabase
        case sqlite(Int32), invalidRecord, ambiguousMatch
    }

    private static let knownStates: Set<String> = ["active", "done"]
    private static let knownReasons: Set<String> = ["success"]

    private let root: URL
    private let database: URL
    private let db: OpaquePointer

    init(root: URL = FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent("Library/Application Support/com.openai.sky.dive/Tasks")) throws {
        self.root = root
        database = try Self.singleDatabase(in: root)
        var handle: OpaquePointer?
        let result = sqlite3_open_v2(database.path, &handle, SQLITE_OPEN_READONLY, nil)
        guard result == SQLITE_OK, let handle else {
            sqlite3_close(handle)
            throw LedgerError.sqlite(result)
        }
        db = handle
    }

    deinit { sqlite3_close(db) }

    private static func singleDatabase(in root: URL) throws -> URL {
        let files = FileManager.default
        var found: URL?
        do {
            let entries = try files.contentsOfDirectory(at: root, includingPropertiesForKeys: [.isDirectoryKey, .isSymbolicLinkKey])
            for directory in entries {
                let info = try directory.resourceValues(forKeys: [.isDirectoryKey, .isSymbolicLinkKey])
                guard info.isSymbolicLink != true, info.isDirectory == true else { continue }
                let names = try files.contentsOfDirectory(atPath: directory.path)
                guard names.contains("primary.sqlite3") else { continue }
                guard found == nil else { throw LedgerError.ambiguousDatabase }
                let file = directory.appendingPathComponent("primary.sqlite3")
                let attributes = try files.attributesOfItem(atPath: file.path)
                guard attributes[.type] as? FileAttributeType == .typeRegular else {
                    throw LedgerError.unreadableDatabase
                }
                found = file
            }
        } catch let error as LedgerError {
            throw error
        } catch {
            // Do not propagate paths or account identifiers in filesystem errors.
            throw LedgerError.unreadableDatabase
        }
        guard let found else { throw LedgerError.missingDatabase }
        return found
    }

    private func prepare(_ sql: String) throws -> OpaquePointer {
        guard try Self.singleDatabase(in: root) == database else { throw LedgerError.databaseChanged }
        var statement: OpaquePointer?
        let result = sqlite3_prepare_v2(db, sql, -1, &statement, nil)
        guard result == SQLITE_OK, let statement else { throw LedgerError.sqlite(result) }
        return statement
    }

    func baseline() throws -> Int64 {
        let statement = try prepare("SELECT COALESCE(MAX(id), 0) FROM tasks")
        defer { sqlite3_finalize(statement) }
        let result = sqlite3_step(statement)
        guard result == SQLITE_ROW else { throw LedgerError.sqlite(result) }
        return sqlite3_column_int64(statement, 0)
    }

    func match(after: Int64, prompt: String) throws -> AppReceipt? {
        // Finalize even on an early match so the next poll gets a new WAL snapshot.
        let statement = try prepare("SELECT id, record FROM tasks WHERE id > ?1 ORDER BY id DESC")
        defer { sqlite3_finalize(statement) }
        let bound = sqlite3_bind_int64(statement, 1, after)
        guard bound == SQLITE_OK else { throw LedgerError.sqlite(bound) }

        var found: AppReceipt?
        while true {
            let result = sqlite3_step(statement)
            if result == SQLITE_DONE { return found }
            guard result == SQLITE_ROW else { throw LedgerError.sqlite(result) }
            let record = try Self.decodeRecord(statement, column: 1)
            guard let request = record["request"], Self.matches(request, prompt: prompt) else { continue }
            // Two rows with the same top-level request are ambiguous: fail closed.
            guard found == nil else { throw LedgerError.ambiguousMatch }
            found = Self.receipt(id: sqlite3_column_int64(statement, 0), record: record)
        }
    }

    func lookup(id: Int64) throws -> AppReceipt? {
        let statement = try prepare("SELECT record FROM tasks WHERE id = ?1")
        defer { sqlite3_finalize(statement) }
        let bound = sqlite3_bind_int64(statement, 1, id)
        guard bound == SQLITE_OK else { throw LedgerError.sqlite(bound) }
        let result = sqlite3_step(statement)
        if result == SQLITE_DONE { return nil }
        guard result == SQLITE_ROW else { throw LedgerError.sqlite(result) }
        let record = try Self.decodeRecord(statement, column: 0)
        return Self.receipt(id: id, record: record)
    }

    /// True when the official pending table holds any row. A missing or
    /// unreadable pending schema throws, so callers fail closed.
    func hasPending() throws -> Bool {
        let statement = try prepare("SELECT EXISTS(SELECT 1 FROM pending)")
        defer { sqlite3_finalize(statement) }
        let result = sqlite3_step(statement)
        guard result == SQLITE_ROW else { throw LedgerError.sqlite(result) }
        return sqlite3_column_int64(statement, 0) != 0
    }

    private static func decodeRecord(_ statement: OpaquePointer, column: Int32) throws -> [String: Any] {
        guard let bytes = sqlite3_column_blob(statement, column) else { throw LedgerError.invalidRecord }
        let data = Data(bytes: bytes, count: Int(sqlite3_column_bytes(statement, column)))
        guard let record = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else {
            throw LedgerError.invalidRecord
        }
        return record
    }

    private static func receipt(id: Int64, record: [String: Any]) -> AppReceipt {
        let state = (record["state"] as? String).flatMap { knownStates.contains($0) ? $0 : nil } ?? "unknown"
        let reason = (record["reason"] as? String).flatMap { knownReasons.contains($0) ? $0 : nil }
        return AppReceipt(id: id, state: state, reason: reason)
    }

    private static func matches(_ request: Any, prompt: String) -> Bool {
        // Compare the decoded UTF-8 literally, without trimming or Unicode normalization.
        // Only the top-level request text counts: exactly one text segment, equal to the prompt.
        if let raw = request as? String {
            if raw.utf8.elementsEqual(prompt.utf8) { return true }
            guard let json = try? JSONSerialization.jsonObject(with: Data(raw.utf8)) else { return false }
            return isOnly(prompt, in: textSegments(json, depth: 0))
        }
        return isOnly(prompt, in: textSegments(request, depth: 0))
    }

    // Swift String == uses canonical equivalence, so compare raw UTF-8 bytes instead.
    private static func isOnly(_ prompt: String, in segments: [String]) -> Bool {
        segments.count == 1 && segments[0].utf8.elementsEqual(prompt.utf8)
    }

    /// Collects top-level text segments: strings inside `text`/`content` keys,
    /// walking arrays of parts but never other keys (metadata, context, history).
    private static func textSegments(_ value: Any, depth: Int) -> [String] {
        guard depth < 3 else { return [] }
        if let array = value as? [Any] {
            return array.flatMap { part -> [String] in
                if let string = part as? String { return [string] }
                return textSegments(part, depth: depth + 1)
            }
        }
        if let object = value as? [String: Any] {
            return ["text", "content"].flatMap { key -> [String] in
                guard let child = object[key] else { return [] }
                if let string = child as? String { return [string] }
                return textSegments(child, depth: depth + 1)
            }
        }
        return []
    }
}
