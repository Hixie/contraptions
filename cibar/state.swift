import Foundation
import SQLite3

/// What cibar knows, kept in an SQLite database as a row for each thing it
/// knows, so that saving writes only the rows that changed since the last
/// save. A database that is not one SQLite can read is moved aside, with
/// `.unreadable` added to its name, and a new one made. A JSON file at
/// `legacy`, which earlier versions of cibar saved instead, is what is known
/// while it is there: it is taken in, and removed once saved. Rows this
/// version cannot read, as a later version's may not be, are left as they
/// are.
final class StateStore {
    /// What was saved, as it was read.
    let restored: WatchState
    private var database: OpaquePointer?
    /// The rows as last saved, of those this version can read.
    private var saved: [Row: Data] = [:]

    private struct Row: Hashable {
        var kind: String
        var key: String
    }

    private struct DatabaseProblem: Error, CustomStringConvertible {
        var code: Int32
        var description: String

        /// Whether the file is not a database SQLite can read, rather than
        /// one it cannot use for now, as when it is busy or the disk is full.
        var unreadable: Bool {
            [SQLITE_NOTADB, SQLITE_CORRUPT].contains(code & 0xff)
        }
    }

    init(url: URL, legacy: URL) {
        try? FileManager.default.createDirectory(at: url.deletingLastPathComponent(),
                                                 withIntermediateDirectories: true)
        var rows: [Row: Data] = [:]
        do {
            (database, rows) = try Self.open(url)
        } catch let error as DatabaseProblem where error.unreadable {
            let aside = url.appendingPathExtension("unreadable")
            for suffix in ["", "-wal", "-shm"] {
                try? FileManager.default.removeItem(atPath: aside.path + suffix)
                try? FileManager.default.moveItem(atPath: url.path + suffix, toPath: aside.path + suffix)
            }
            log("cannot read \(url.path), so it is now \(aside.lastPathComponent): \(error)")
            do {
                (database, rows) = try Self.open(url)
            } catch {
                log("cannot make \(url.path), so what cibar knows will not be saved: \(error)")
            }
        } catch {
            log("cannot open \(url.path), so what cibar knows will not be saved: \(error)")
        }
        let (state, understood) = Self.state(from: rows)
        saved = rows.filter { understood.contains($0.key) }
        let fromLegacy = readState(from: legacy)
        if FileManager.default.fileExists(atPath: legacy.path) {
            restored = fromLegacy
            if write(fromLegacy) != nil {
                try? FileManager.default.removeItem(at: legacy)
            }
        } else {
            restored = state
        }
    }

    deinit {
        sqlite3_close(database)
    }

    /// Saves `state`, writing the rows that differ from those last saved,
    /// and gives how many it wrote, or nothing when it could not save. With
    /// no database, which has been logged, it saves nothing.
    @discardableResult
    func write(_ state: WatchState) -> Int? {
        guard let database else { return nil }
        let rows = rows(of: state)
        let removed = saved.keys.filter { rows[$0] == nil }
        let changed = rows.filter { saved[$0.key] != $0.value }
        do {
            guard !removed.isEmpty || !changed.isEmpty else { return 0 }
            try Self.execute("begin immediate", in: database)
            do {
                try Self.run("delete from entries where kind = ? and key = ?", in: database,
                             removed.map { [Data($0.kind.utf8), Data($0.key.utf8)] })
                try Self.run("insert or replace into entries (kind, key, value) values (?, ?, ?)", in: database,
                             changed.map { [Data($0.key.kind.utf8), Data($0.key.key.utf8), $0.value] })
                try Self.execute("commit", in: database)
            } catch {
                sqlite3_exec(database, "rollback", nil, nil, nil)
                throw error
            }
            saved = rows
            return removed.count + changed.count
        } catch {
            log("cannot save what cibar knows: \(error)")
            return nil
        }
    }

    private static func open(_ url: URL) throws -> (OpaquePointer, [Row: Data]) {
        var opened: OpaquePointer?
        let code = sqlite3_open(url.path, &opened)
        guard code == SQLITE_OK, let database = opened else {
            sqlite3_close(opened)
            throw DatabaseProblem(code: code, description: String(cString: sqlite3_errstr(code)))
        }
        do {
            try execute("pragma journal_mode = wal", in: database)
            try execute("pragma synchronous = normal", in: database)
            try execute("""
                create table if not exists entries (kind blob not null, key blob not null, value blob not null,
                                                    primary key (kind, key)) without rowid
                """, in: database)
            var statement: OpaquePointer?
            guard sqlite3_prepare_v2(database, "select kind, key, value from entries", -1, &statement, nil)
                    == SQLITE_OK, let statement else {
                throw problem(in: database)
            }
            defer { sqlite3_finalize(statement) }
            var rows: [Row: Data] = [:]
            func column(_ index: Int32) -> Data {
                sqlite3_column_blob(statement, index).map {
                    Data(bytes: $0, count: Int(sqlite3_column_bytes(statement, index)))
                } ?? Data()
            }
            while true {
                switch sqlite3_step(statement) {
                case SQLITE_ROW:
                    rows[Row(kind: String(decoding: column(0), as: UTF8.self),
                             key: String(decoding: column(1), as: UTF8.self))] = column(2)
                case SQLITE_DONE:
                    return (database, rows)
                default:
                    throw problem(in: database)
                }
            }
        } catch {
            sqlite3_close(database)
            throw error
        }
    }

    private static func problem(in database: OpaquePointer) -> DatabaseProblem {
        DatabaseProblem(code: sqlite3_errcode(database), description: String(cString: sqlite3_errmsg(database)))
    }

    private static func execute(_ sql: String, in database: OpaquePointer) throws {
        guard sqlite3_exec(database, sql, nil, nil, nil) == SQLITE_OK else { throw problem(in: database) }
    }

    /// Runs `sql` once for each list of values.
    private static func run(_ sql: String, in database: OpaquePointer, _ each: [[Data]]) throws {
        guard !each.isEmpty else { return }
        var prepared: OpaquePointer?
        guard sqlite3_prepare_v2(database, sql, -1, &prepared, nil) == SQLITE_OK, let statement = prepared else {
            throw problem(in: database)
        }
        defer { sqlite3_finalize(statement) }
        /// Binds `values` from `index` on, each only while it is stepped.
        func step(_ values: ArraySlice<Data>, from index: Int32) throws {
            guard let value = values.first else {
                guard sqlite3_step(statement) == SQLITE_DONE else { throw problem(in: database) }
                return
            }
            try value.withUnsafeBytes { bytes in
                if let start = bytes.baseAddress {
                    sqlite3_bind_blob(statement, index, start, Int32(bytes.count), nil)
                } else {
                    sqlite3_bind_zeroblob(statement, index, 0)
                }
                try step(values.dropFirst(), from: index + 1)
            }
        }
        for values in each {
            defer {
                sqlite3_reset(statement)
                sqlite3_clear_bindings(statement)
            }
            try step(values[...], from: 1)
        }
    }

    /// The rows that say `state`. One that cannot be encoded is as last
    /// saved.
    private func rows(of state: WatchState) -> [Row: Data] {
        let encoder = JSONEncoder()
        // So that what has not changed is written the same each time.
        encoder.outputFormatting = .sortedKeys
        var rows: [Row: Data] = [:]
        func add<Value: Encodable>(_ kind: String, _ key: [String], _ value: Value) {
            let row = Row(kind: kind, key: key.joined(separator: "\u{0}"))
            do {
                rows[row] = try encoder.encode(value)
            } catch {
                log("cannot save the \(kind) \(key.joined(separator: " ")): \(error)")
                rows[row] = saved[row]
            }
        }
        func key(_ workflowBranch: WorkflowBranch) -> [String] {
            [workflowBranch.repository, workflowBranch.path, workflowBranch.branch]
        }
        for entry in state.verdicts { add("verdict", key(entry.workflowBranch) + [entry.job], entry) }
        for pass in state.passes { add("pass", key(pass.workflowBranch), pass) }
        for forgetting in state.forgotten { add("forgotten", key(forgetting.workflowBranch), forgetting) }
        for record in state.failedRuns { add("failedRun", [String(record.run)], record) }
        for (repository, branch) in state.defaultBranches { add("defaultBranch", [repository], branch) }
        for (repository, time) in state.defaultBranchRuns { add("defaultBranchRun", [repository], time) }
        for (repository, activity) in state.defaultBranchActivity {
            add("defaultBranchActivity", [repository], activity)
        }
        return rows
    }

    /// What `rows` say, and which of them this version can read.
    private static func state(from rows: [Row: Data]) -> (WatchState, Set<Row>) {
        let decoder = JSONDecoder()
        var state = WatchState()
        var understood: Set<Row> = []
        for (row, value) in rows {
            func take<Value: Decodable>(_ type: Value.Type, _ use: (Value) -> Void) {
                guard let read = try? decoder.decode(type, from: value) else { return }
                use(read)
                understood.insert(row)
            }
            switch row.kind {
            case "verdict": take(WatchState.Entry.self) { state.verdicts.append($0) }
            case "pass": take(WatchState.Pass.self) { state.passes.append($0) }
            case "forgotten": take(WatchState.Forgetting.self) { state.forgotten.append($0) }
            case "failedRun": take(WatchState.RunRecord.self) { state.failedRuns.append($0) }
            case "defaultBranch": take(String.self) { state.defaultBranches[row.key] = $0 }
            case "defaultBranchRun": take(Date.self) { state.defaultBranchRuns[row.key] = $0 }
            case "defaultBranchActivity": take(Activity.self) { state.defaultBranchActivity[row.key] = $0 }
            default: break
            }
        }
        return (state, understood)
    }
}

/// What cibar saved in `url` when it last ran, or nothing when it saved
/// nothing. A file that cannot be read is moved aside, with `.unreadable`
/// added to its name, so that saving does not replace it.
func readState(from url: URL) -> WatchState {
    readState(from: url, or: WatchState())
}

/// What cibar saved in `url` when it last ran, or `empty` when it saved
/// nothing or what it saved cannot be read, which is then moved aside.
func readState<State: Decodable>(from url: URL, or empty: State) -> State {
    guard FileManager.default.fileExists(atPath: url.path) else { return empty }
    do {
        return try JSONDecoder().decode(State.self, from: Data(contentsOf: url))
    } catch {
        let aside = url.appendingPathExtension("unreadable")
        try? FileManager.default.removeItem(at: aside)
        try? FileManager.default.moveItem(at: url, to: aside)
        log("cannot read \(url.path), so it is now \(aside.lastPathComponent): \(error)")
        return empty
    }
}

func write<State: Encodable>(_ state: State, to url: URL) {
    do {
        try FileManager.default.createDirectory(at: url.deletingLastPathComponent(),
                                                withIntermediateDirectories: true)
        try JSONEncoder().encode(state).write(to: url, options: .atomic)
    } catch {
        log("cannot save what cibar knows: \(error)")
    }
}

/// Saves what cibar knows on a queue of its own, one write at a time. Saves
/// asked for while a write is under way become one more write once it
/// ends, of what cibar knows then. Its methods run on the main thread.
final class StateWriter {
    private let snapshot: () -> WatchState
    private let write: (WatchState) -> Void
    private let queue = DispatchQueue(label: "local.cibar.save")
    private var writing = false
    private var again = false

    init(snapshot: @escaping () -> WatchState, write: @escaping (WatchState) -> Void) {
        self.snapshot = snapshot
        self.write = write
    }

    func save() {
        guard !writing else {
            again = true
            return
        }
        writing = true
        again = false
        let state = snapshot()
        queue.async { [write, weak self] in
            write(state)
            DispatchQueue.main.async { self?.written() }
        }
    }

    private func written() {
        writing = false
        if again {
            save()
        }
    }

    /// Waits for any write under way, then writes what cibar knows now.
    func flush() {
        queue.sync {}
        write(snapshot())
    }
}
