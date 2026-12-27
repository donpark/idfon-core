import Foundation
import os
import SQLite3

/// The message log in SQLite: one row per message, written as messages
/// change instead of rewriting the whole history.
///
/// It lives in Application Support (`Idfon/messages/<identity>/`, beside the
/// daemon's `Idfon/daemon`): the
/// device keeps all the history it can, and iOS never clears it to free
/// space, as it may clear Caches. Keeping history beyond the device is a
/// paid service's job, not this file's.
///
/// A row is the message's stored JSON (`body`) plus the columns the store
/// reads without decoding: its chat (room id or peer id), time, and `seq`,
/// the log's order. The log only appends, updates in place and removes, so a
/// row keeps the `seq` it got when it was first written.
///
/// Not thread-safe: an app's store drives one instance from one serial queue.
public final class MessageDatabase {
    public struct Row: Equatable, Sendable {
        public let id: String
        public let chat: String
        public let timestamp: Date
        public let body: Data
        /// What search finds the message by; nil if search skips it.
        public var text: String?
        /// Event ids folded into this row (streamed transcript parts): the
        /// replay dedupe needs them without decoding the body.
        public var merged: [String]
        /// Still sending or waiting: always loaded, so the outbox sees it.
        public var pending: Bool

        public init(id: String, chat: String, timestamp: Date, body: Data, text: String? = nil,
                    merged: [String] = [], pending: Bool = false) {
            self.id = id
            self.chat = chat
            self.timestamp = timestamp
            self.body = body
            self.text = text
            self.merged = merged
            self.pending = pending
        }
    }

    /// Bumped when the schema changes, together with a step in `steps` that
    /// brings the version before it here.
    /// WARNING: Regression Zone. A bump used to drop the tables: every
    /// message on the phone, gone with an app update. Nothing here may drop
    /// a table. A version this build can't read is set aside whole
    /// (`setAside`) and put back by a build that can (`putBack`). Check:
    /// `testEveryOlderShapeKeepsItsMessages` opens databases written with
    /// the older schemas; add the shape you are leaving to it.
    static let schemaVersion = 3

    /// What changes a database of the version it is keyed by into the next.
    /// The current tables, indexes and triggers are made after the last one
    /// (`schema`) and the search index is filled again, so a step only
    /// changes what `messages` itself holds.
    static let steps: [Int: String] = [
        // 1 (never numbered in the file) had no search text.
        1: "ALTER TABLE messages ADD COLUMN text TEXT;",
        // 2 didn't say which events a row holds, nor which rows still wait.
        2: """
            ALTER TABLE messages ADD COLUMN merged TEXT;
            ALTER TABLE messages ADD COLUMN pending INTEGER NOT NULL DEFAULT 0;
            """,
    ]

    /// Whether this build can read a database of `version`, as it is or
    /// through `steps`.
    static func reads(version: Int) -> Bool {
        version <= schemaVersion && (version..<schemaVersion).allSatisfy { steps[$0] != nil }
    }

    private var db: OpaquePointer?
    private var upsert: OpaquePointer?
    private var delete: OpaquePointer?
    public let url: URL
    /// SQLite found the file damaged (corrupt, or not a database) while
    /// reading or writing it. Its owner then calls `replaceDamaged`.
    public private(set) var isDamaged = false
    /// The file before this one was damaged, and some or all of its messages
    /// couldn't be read: they are missing here, and the person should hear
    /// it once.
    public private(set) var lostMessages = false
    private static let log = Logger(subsystem: "app.idfon", category: "MessageDatabase")

    /// Where an identity's log lives.
    public static func location(identity: String) -> URL {
        let name = identity.isEmpty ? "default" : identity.replacingOccurrences(of: "/", with: "_")
        return FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
            .appendingPathComponent("Idfon/messages/\(name)", isDirectory: true)
            .appendingPathComponent("messages.sqlite")
    }

    /// Opens (creating if needed) the database at `url`; nil if SQLite
    /// can't right now (locked files before the first unlock, a full disk, a
    /// lock another connection holds), which leaves the file as it is.
    ///
    /// Two files it doesn't open as they are: one of a schema version this
    /// build doesn't know is set aside, to be put back by a build that does,
    /// and a damaged one is set aside with what can still be read of it
    /// copied into the new one (`lostMessages` if that isn't all).
    public init?(url: URL) {
        self.url = url
        do {
            try FileManager.default.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
        } catch {
            Self.log.error("idfon messages db: no directory for \(url.path, privacy: .public): \(error.localizedDescription, privacy: .public)")
        }
        var opened = open()
        if case .unknownVersion(let version) = opened {
            guard let aside = setAside(as: "v\(version)") else { return nil }
            Self.log.error("idfon messages db: version \(version) is not one this build reads; set aside as \(aside.lastPathComponent, privacy: .public)")
            opened = open()
        }
        switch opened {
        case .open:
            rescue()
            putBack()
        case .damaged: guard replaceDamaged() else { return nil }
        case .refused, .unknownVersion: return nil
        }
    }

    private enum Opened { case open, refused, damaged, unknownVersion(Int) }

    /// Opens `url`, brings an older schema here step by step, and makes what
    /// a new file lacks. Anything but `.open` leaves it closed.
    private func open() -> Opened {
        isDamaged = false
        func failed(_ what: String) -> Opened {
            noteDamage()
            Self.log.error("idfon messages db: \(what, privacy: .public) at \(self.url.path, privacy: .public): \(Self.message(self.db), privacy: .public)")
            let damaged = isDamaged
            close()
            return damaged ? .damaged : .refused
        }
        guard sqlite3_open_v2(url.path, &db, SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE | SQLITE_OPEN_FULLMUTEX, nil) == SQLITE_OK else {
            return failed("open failed")
        }
        guard exec("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;") else { return failed("no journal") }
        guard let found = version else { return failed("can't read the schema version") }
        guard Self.reads(version: found) else {
            // Everything into the one file that is about to be moved.
            exec("PRAGMA wal_checkpoint(TRUNCATE)")
            close()
            return .unknownVersion(found)
        }
        // One transaction: a kill or a full disk halfway leaves the file as
        // it was, at its old version.
        let steps = (found..<Self.schemaVersion).compactMap { Self.steps[$0] }.joined(separator: "\n")
        guard exec("BEGIN IMMEDIATE"), steps.isEmpty || exec(steps), makeSearchIndex(), exec(Self.schema),
              steps.isEmpty || exec("INSERT INTO messages_fts(messages_fts) VALUES ('rebuild')"),
              exec("COMMIT") else { return failed("couldn't make the schema") }
        if !steps.isEmpty { Self.log.log("idfon messages db: moved from version \(found) to \(Self.schemaVersion)") }
        // A new row takes the next seq; an existing one keeps its own.
        upsert = prepare("""
            INSERT INTO messages (id, chat, ts, seq, body, text, merged, pending)
            VALUES (?1, ?2, ?3, (SELECT COALESCE(MAX(seq), 0) + 1 FROM messages), ?4, ?5, ?6, ?7)
            ON CONFLICT(id) DO UPDATE SET chat = excluded.chat, ts = excluded.ts, body = excluded.body,
                text = excluded.text, merged = excluded.merged, pending = excluded.pending
            """)
        delete = prepare("DELETE FROM messages WHERE id = ?1")
        guard upsert != nil, delete != nil else { return failed("can't write") }
        return .open
    }

    /// `text` is indexed for search by trigram FTS5: any substring, in any
    /// script, ignoring case and accents, like the in-memory search was.
    /// Accent folding for trigram needs SQLite 3.45; older systems (iOS 18)
    /// get plain trigram rather than no database.
    private func makeSearchIndex() -> Bool {
        let fts = "CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(text, content='messages', content_rowid='rowid', tokenize="
        return exec(fts + "'trigram remove_diacritics 1');", quiet: true) || exec(fts + "'trigram');")
    }

    /// The current schema; triggers keep the search index in step with the
    /// table.
    private static let schema = """
        CREATE TABLE IF NOT EXISTS messages (
            id   TEXT PRIMARY KEY,
            chat TEXT NOT NULL,
            ts   REAL NOT NULL,
            seq  INTEGER NOT NULL,
            body BLOB NOT NULL,
            text TEXT,
            merged TEXT,
            pending INTEGER NOT NULL DEFAULT 0
        );
        CREATE INDEX IF NOT EXISTS messages_seq ON messages(seq);
        CREATE INDEX IF NOT EXISTS messages_chat_ts ON messages(chat, ts);
        CREATE INDEX IF NOT EXISTS messages_chat_seq ON messages(chat, seq);
        CREATE TRIGGER IF NOT EXISTS messages_ai AFTER INSERT ON messages BEGIN
            INSERT INTO messages_fts(rowid, text) VALUES (new.rowid, new.text);
        END;
        CREATE TRIGGER IF NOT EXISTS messages_ad AFTER DELETE ON messages BEGIN
            INSERT INTO messages_fts(messages_fts, rowid, text) VALUES ('delete', old.rowid, old.text);
        END;
        CREATE TRIGGER IF NOT EXISTS messages_au AFTER UPDATE ON messages BEGIN
            INSERT INTO messages_fts(messages_fts, rowid, text) VALUES ('delete', old.rowid, old.text);
            INSERT INTO messages_fts(rowid, text) VALUES (new.rowid, new.text);
        END;
        PRAGMA user_version = \(schemaVersion);
        """

    // MARK: - Files set aside

    /// `messages.<tag>.sqlite` beside `url`, then `messages.<tag>-2.sqlite`, …
    private func asideURL(_ tag: String, _ number: Int) -> URL {
        let base = url.deletingPathExtension().lastPathComponent
        return url.deletingLastPathComponent()
            .appendingPathComponent("\(base).\(tag)\(number == 1 ? "" : "-\(number)").\(url.pathExtension)")
    }

    /// The files set aside under `tag`, the last one written first.
    private func aside(_ tag: String) -> [URL] {
        func written(_ file: URL) -> Date {
            (try? FileManager.default.attributesOfItem(atPath: file.path)[.modificationDate]) as? Date ?? .distantPast
        }
        return (1...99).map { asideURL(tag, $0) }
            .filter { FileManager.default.fileExists(atPath: $0.path) }
            .sorted { written($0) > written($1) }
    }

    /// A damaged file: `rescue` until what can be read of it is in the new
    /// one, `damaged` from then on.
    private static let rescueTag = "rescue"
    private static let damagedTag = "damaged"
    /// How many damaged files stay: a disk that keeps damaging them must not
    /// fill up with them.
    private static let damagedKept = 2

    /// Whether a file named `name` beside a database is a damaged one set
    /// aside. SQLite can't copy it, so a transfer to another phone, which
    /// fails on a database it can't copy, has to leave it.
    public static func isDamagedCopy(_ name: String) -> Bool {
        [rescueTag, damagedTag].contains { name.contains(".\($0).") || name.contains(".\($0)-") }
    }

    /// Moves the closed file, whole, to a free name with `tag`; nil if it
    /// couldn't, with the file still where it was.
    private func setAside(as tag: String) -> URL? {
        let fm = FileManager.default
        guard let number = (1...99).first(where: { !fm.fileExists(atPath: asideURL(tag, $0).path) }) else { return nil }
        let target = asideURL(tag, number)
        // What SQLite keeps beside the file goes first: a kill in between
        // must not leave another database's log next to a new file.
        for side in ["-wal", "-shm"] where fm.fileExists(atPath: url.path + side) {
            try? fm.removeItem(atPath: target.path + side)
            guard (try? fm.moveItem(atPath: url.path + side, toPath: target.path + side)) != nil else { return nil }
        }
        do {
            try fm.moveItem(at: url, to: target)
        } catch {
            for side in ["-wal", "-shm"] { try? fm.moveItem(atPath: target.path + side, toPath: url.path + side) }
            Self.log.error("idfon messages db: couldn't set the file aside: \(error.localizedDescription, privacy: .public)")
            return nil
        }
        return target
    }

    private static func remove(_ file: URL) {
        for side in ["", "-wal", "-shm"] { try? FileManager.default.removeItem(atPath: file.path + side) }
    }

    /// Databases an earlier build set aside because it didn't know their
    /// version, and this one does: their messages come back, before the ones
    /// written since. A row in both (the daemon replays recent messages into
    /// a new log) keeps its old place and its newer content. Safe to run
    /// again after a kill: the file goes only once its rows are saved.
    private func putBack() {
        for version in stride(from: Self.schemaVersion, through: 1, by: -1) where Self.reads(version: version) {
            for file in aside("v\(version)") {
                // Opened as itself first, for the steps it may need.
                guard let old = MessageDatabase(url: file) else { continue }
                if old.lostMessages { lostMessages = true }
                let count = old.count
                old.exec("PRAGMA wal_checkpoint(TRUNCATE)")
                old.close()
                guard copyIn(file) else { continue }
                Self.remove(file)
                Self.log.log("idfon messages db: put back \(count) message(s) of \(file.lastPathComponent, privacy: .public)")
            }
        }
    }

    /// Every row of the current-version database `file`, in front of ours.
    private func copyIn(_ file: URL) -> Bool {
        guard let attach = prepare("ATTACH DATABASE ?1 AS old") else { return false }
        sqlite3_bind_text(attach, 1, file.path, -1, Self.transient)
        let attached = step(attach) == SQLITE_DONE
        sqlite3_finalize(attach)
        guard attached else { return false }
        defer { exec("DETACH DATABASE old") }
        guard exec("BEGIN IMMEDIATE") else { return false }
        if exec("""
            UPDATE messages SET seq = seq + (SELECT COALESCE(MAX(seq), 0) FROM old.messages);
            INSERT INTO messages (id, chat, ts, seq, body, text, merged, pending)
                SELECT id, chat, ts, seq, body, text, merged, pending FROM old.messages WHERE true ORDER BY seq
                ON CONFLICT(id) DO UPDATE SET seq = excluded.seq;
            COMMIT;
            """) { return true }
        exec("ROLLBACK")
        return false
    }

    /// SQLite says the file is damaged (`isDamaged`): sets it aside and
    /// starts a new one with what can still be read of it. False if the file couldn't be moved or a new one
    /// not made; this database is closed then, and the next `init` goes on
    /// from there.
    ///
    /// Only for damage SQLite names (`noteDamage`): files that can't be read
    /// for any other reason are fine and must stay where they are.
    public func replaceDamaged() -> Bool {
        close()
        guard setAside(as: Self.rescueTag) != nil, case .open = open() else { return false }
        rescue()
        return true
    }

    /// Finishes with damaged files set aside: now, or at the next open after
    /// a kill or a full disk.
    private func rescue() {
        for file in aside(Self.rescueTag) {
            guard let saved = salvage(file) else { continue }
            // The search index alone can be damaged: every message is here.
            if !saved.whole { lostMessages = true }
            // Named for good last: until then, the next open does it again.
            let kept = aside(Self.damagedTag)
            kept.dropFirst(Self.damagedKept - 1).forEach(Self.remove)
            guard let number = (1...99).first(where: { !FileManager.default.fileExists(atPath: asideURL(Self.damagedTag, $0).path) })
            else { continue }
            let target = asideURL(Self.damagedTag, number)
            for side in ["-wal", "-shm", ""] { try? FileManager.default.moveItem(atPath: file.path + side, toPath: target.path + side) }
            Self.log.error("idfon messages db: damaged; set aside as \(target.lastPathComponent, privacy: .public), \(saved.count) message(s) read from it, whole=\(saved.whole)")
        }
    }

    /// Copies the rows that can still be read from the damaged `file`: from
    /// the oldest up to the damage, then from the newest down to it.
    /// How many are here now, and whether that is all of them; nil if they
    /// couldn't be saved.
    private func salvage(_ file: URL) -> (count: Int, whole: Bool)? {
        var old: OpaquePointer?
        defer { sqlite3_close(old) }
        guard sqlite3_open_v2(file.path, &old, SQLITE_OPEN_READWRITE, nil) == SQLITE_OK,
              let insert = prepare("""
                INSERT OR IGNORE INTO messages (id, chat, ts, seq, body, text, merged, pending)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                """) else { return nil }
        defer { sqlite3_finalize(insert) }
        guard exec("BEGIN IMMEDIATE") else { return nil }
        // Ours, if any were written meanwhile, come after them.
        var whole = false
        var ok = count == 0 || exec("UPDATE messages SET seq = seq + 1000000000")
        for order in ["ASC", "DESC"] where ok {
            var read: OpaquePointer?
            defer { sqlite3_finalize(read) }
            // The current columns only: a damaged file of an older shape
            // isn't worth steps of its own.
            guard sqlite3_prepare_v2(old, "SELECT id, chat, ts, seq, body, text, merged, pending FROM messages ORDER BY rowid \(order)",
                                     -1, &read, nil) == SQLITE_OK else { break }
            var result = sqlite3_step(read)
            while ok, result == SQLITE_ROW {
                sqlite3_reset(insert)
                for column in 0..<Int32(8) { sqlite3_bind_value(insert, column + 1, sqlite3_column_value(read, column)) }
                if sqlite3_column_type(read, 0) == SQLITE_TEXT, sqlite3_column_type(read, 1) == SQLITE_TEXT {
                    ok = step(insert) == SQLITE_DONE
                }
                result = sqlite3_step(read)
            }
            // Read to its end: nothing left for the other direction.
            if result == SQLITE_DONE {
                whole = order == "ASC"
                break
            }
        }
        sqlite3_reset(insert)
        if ok, exec("COMMIT") { return (count, whole) }
        exec("ROLLBACK")
        return nil
    }

    /// Marks the database damaged if that is what the last call failed with:
    /// SQLITE_CORRUPT or SQLITE_NOTADB, and nothing else. Busy, locked, IO,
    /// permission and full-disk errors pass, and the messages are all there.
    private func noteDamage() {
        let code = sqlite3_errcode(db) & 0xff
        if code == SQLITE_CORRUPT || code == SQLITE_NOTADB { isDamaged = true }
    }

    /// `sqlite3_step`, noting damage.
    private func step(_ statement: OpaquePointer?) -> Int32 {
        let result = sqlite3_step(statement)
        if result != SQLITE_ROW, result != SQLITE_DONE { noteDamage() }
        return result
    }

    deinit { close() }

    private func close() {
        sqlite3_finalize(upsert)
        sqlite3_finalize(delete)
        upsert = nil
        delete = nil
        sqlite3_close(db)
        db = nil
    }

    /// Writes `rows` (in order: new rows get increasing seq) and removes
    /// `deletes`, in one transaction. False if anything failed (rolled back).
    @discardableResult
    public func apply(rows: [Row], deletes: [String]) -> Bool {
        guard !rows.isEmpty || !deletes.isEmpty else { return true }
        guard exec("BEGIN IMMEDIATE") else { return false }
        var ok = true
        for row in rows where ok {
            sqlite3_reset(upsert)
            sqlite3_bind_text(upsert, 1, row.id, -1, Self.transient)
            sqlite3_bind_text(upsert, 2, row.chat, -1, Self.transient)
            sqlite3_bind_double(upsert, 3, row.timestamp.timeIntervalSince1970)
            row.body.withUnsafeBytes { bytes in
                _ = sqlite3_bind_blob(upsert, 4, bytes.baseAddress, Int32(bytes.count), Self.transient)
            }
            if let text = row.text {
                sqlite3_bind_text(upsert, 5, text, -1, Self.transient)
            } else {
                sqlite3_bind_null(upsert, 5)
            }
            if row.merged.isEmpty {
                sqlite3_bind_null(upsert, 6)
            } else {
                sqlite3_bind_text(upsert, 6, row.merged.joined(separator: "\n"), -1, Self.transient)
            }
            sqlite3_bind_int(upsert, 7, row.pending ? 1 : 0)
            ok = step(upsert) == SQLITE_DONE
        }
        for id in deletes where ok {
            sqlite3_reset(delete)
            sqlite3_bind_text(delete, 1, id, -1, Self.transient)
            ok = step(delete) == SQLITE_DONE
        }
        if ok, exec("COMMIT") { return true }
        Self.log.error("idfon messages db: write failed: \(Self.message(self.db), privacy: .public)")
        exec("ROLLBACK")
        return false
    }

    /// Every row, in log order.
    public func all() -> [Row] {
        rows("SELECT id, chat, ts, body, text FROM messages ORDER BY seq")
    }

    /// Every chat, and the `seq` of its `perChat`th newest row (null: it has
    /// fewer). Each is one look in the index, whatever the chats hold: every
    /// launch asks, and ranking all rows went through every message there is.
    private static func starts(perChat: Int) -> String {
        """
        WITH RECURSIVE chats(chat) AS (SELECT MIN(chat) FROM messages UNION ALL
            SELECT (SELECT MIN(m.chat) FROM messages m WHERE m.chat > chats.chat) FROM chats WHERE chats.chat IS NOT NULL),
        starts(chat, seq) AS (SELECT chat,
            (SELECT m.seq FROM messages m WHERE m.chat = chats.chat ORDER BY m.seq DESC LIMIT 1 OFFSET \(perChat - 1))
            FROM chats WHERE chat IS NOT NULL)
        """
    }

    /// The latest `perChat` rows of every chat, plus every pending row, in
    /// log order: what the store keeps in memory. Sorted here: SQLite would
    /// sort whole messages.
    public func window(perChat: Int) -> [Row] {
        sequencedRows("""
            \(Self.starts(perChat: perChat)) SELECT id, chat, ts, body, text, seq FROM messages WHERE rowid IN (
                SELECT m.rowid FROM starts JOIN messages m ON m.chat = starts.chat AND m.seq >= COALESCE(starts.seq, 0)
                UNION ALL SELECT rowid FROM messages WHERE pending = 1)
            """, bind: []).sorted { $0.seq < $1.seq }.map(\.row)
    }

    /// For each chat with more rows than `window(perChat:)` holds, the `seq`
    /// of its oldest row there: its older history is the rows below it
    /// (`page`).
    public func floors(perChat: Int) -> [String: Int64] {
        guard let statement = prepare("""
            \(Self.starts(perChat: perChat)) SELECT chat, seq FROM starts
            WHERE EXISTS (SELECT 1 FROM messages m WHERE m.chat = starts.chat AND m.seq < starts.seq)
            """) else { return [:] }
        defer { sqlite3_finalize(statement) }
        var floors: [String: Int64] = [:]
        while step(statement) == SQLITE_ROW {
            floors[Self.text(statement, 0)] = sqlite3_column_int64(statement, 1)
        }
        return floors
    }

    /// Part of a chat's history, in log order, and where the rest starts.
    public struct Page: Sendable {
        public let rows: [Row]
        /// The `seq` of the oldest row here while older rows remain (the
        /// next page is below it); nil once this reaches the chat's start.
        public let floor: Int64?
    }

    /// The newest `limit` rows of `chat` below `seq` (`.max`: all of them).
    public func page(ofChat chat: String, before seq: Int64, limit: Int) -> Page {
        var found = sequencedRows(
            "SELECT id, chat, ts, body, text, seq FROM messages WHERE chat = ?1 AND seq < ?2 ORDER BY seq DESC LIMIT \(limit == .max ? -1 : limit + 1)",
            bind: [chat, seq])
        let more = found.count > limit
        if more { found.removeLast() }
        return Page(rows: found.reversed().map(\.row), floor: more ? found.last?.seq : nil)
    }

    /// `chat`'s rows from row `id` up to (not including) `seq`: the history
    /// down to a message the chat opens at. Nil when `id` isn't in `chat`;
    /// nothing, with `seq` still the floor, when `id` is at or above it.
    public func page(ofChat chat: String, from id: String, before seq: Int64) -> Page? {
        guard let start = self.seq(of: id, inChat: chat) else { return nil }
        guard start < seq else { return Page(rows: [], floor: seq) }
        let found = rows("SELECT id, chat, ts, body, text FROM messages WHERE chat = ?1 AND seq >= ?2 AND seq < ?3 ORDER BY seq",
                         bind: [chat, start, seq])
        let older = count("SELECT COUNT(*) FROM (SELECT 1 FROM messages WHERE chat = ?1 AND seq < ?2 LIMIT 1)",
                          bind: [chat, start]) > 0
        return Page(rows: found, floor: older ? start : nil)
    }

    /// The row stored as `id`, if there is one.
    public func row(id: String) -> Row? {
        rows("SELECT id, chat, ts, body, text FROM messages WHERE id = ?1", bind: [id]).first
    }

    /// The row's place in the log; nil if it isn't stored (or isn't in
    /// `chat`, when given).
    public func seq(of id: String, inChat chat: String? = nil) -> Int64? {
        let sql = chat == nil ? "SELECT seq FROM messages WHERE id = ?1" : "SELECT seq FROM messages WHERE id = ?1 AND chat = ?2"
        guard let statement = prepare(sql) else { return nil }
        defer { sqlite3_finalize(statement) }
        bind(statement, [id] + (chat.map { [$0] } ?? []))
        return step(statement) == SQLITE_ROW ? sqlite3_column_int64(statement, 0) : nil
    }

    /// The newest row of `chat` below `seq` that `match` accepts, read
    /// newest first and stopping there: a message named by something only
    /// its body holds, found without loading the chat.
    public func lastRow(inChat chat: String, before seq: Int64 = .max, where match: (Row) -> Bool) -> Row? {
        guard let statement = prepare(
            "SELECT id, chat, ts, body, text FROM messages WHERE chat = ?1 AND seq < ?2 ORDER BY seq DESC"
        ) else { return nil }
        defer { sqlite3_finalize(statement) }
        bind(statement, [chat, seq])
        while step(statement) == SQLITE_ROW {
            let row = Self.row(statement)
            if match(row) { return row }
        }
        return nil
    }

    /// Removes every row of `chat`.
    @discardableResult
    public func deleteChat(_ chat: String) -> Bool {
        guard let statement = prepare("DELETE FROM messages WHERE chat = ?1") else { return false }
        defer { sqlite3_finalize(statement) }
        bind(statement, [chat])
        return step(statement) == SQLITE_DONE
    }

    /// Every row's key and the event ids folded into it, without bodies.
    public func keys() -> [(id: String, merged: [String])] {
        guard let statement = prepare("SELECT id, merged FROM messages") else { return [] }
        defer { sqlite3_finalize(statement) }
        var keys: [(String, [String])] = []
        while step(statement) == SQLITE_ROW {
            let id = Self.text(statement, 0)
            let merged = sqlite3_column_text(statement, 1).map { String(cString: $0).components(separatedBy: "\n") } ?? []
            keys.append((id, merged))
        }
        return keys
    }

    /// One chat's rows, oldest first.
    public func rows(inChat chat: String) -> [Row] {
        rows("SELECT id, chat, ts, body, text FROM messages WHERE chat = ?1 ORDER BY ts, seq", bind: [chat])
    }

    /// One chat's rows in log order.
    public func history(ofChat chat: String) -> [Row] {
        rows("SELECT id, chat, ts, body, text FROM messages WHERE chat = ?1 ORDER BY seq", bind: [chat])
    }

    /// Rows whose text contains `phrase` (ignoring case and accents), newest
    /// first, optionally in one chat. Three characters or more use the
    /// trigram index; shorter phrases (many Korean words are two) scan the
    /// text column, still without decoding a message.
    public func search(_ phrase: String, inChat chat: String? = nil, limit: Int = 100) -> [Row] {
        let match = Self.matching(phrase)
        let chatClause = chat == nil ? "" : " AND m.chat = ?2"
        return rows("SELECT m.id, m.chat, m.ts, m.body, m.text \(match.from)\(chatClause) ORDER BY m.ts DESC LIMIT \(limit)",
                    bind: [match.pattern] + (chat.map { [$0] } ?? []))
    }

    /// Every chat with a row whose text contains `phrase`, as `search` finds
    /// them: a chat list filtered by what was said, past what is in memory.
    public func chats(matching phrase: String) -> Set<String> {
        let match = Self.matching(phrase)
        guard let statement = prepare("SELECT DISTINCT m.chat \(match.from)") else { return [] }
        defer { sqlite3_finalize(statement) }
        bind(statement, [match.pattern])
        var chats = Set<String>()
        while step(statement) == SQLITE_ROW { chats.insert(Self.text(statement, 0)) }
        return chats
    }

    /// The FROM and WHERE that find `phrase` in rows `m`, bound as ?1.
    private static func matching(_ phrase: String) -> (from: String, pattern: String) {
        if phrase.count >= 3 {
            return ("FROM messages_fts JOIN messages m ON m.rowid = messages_fts.rowid WHERE messages_fts MATCH ?1",
                    "\"" + phrase.replacingOccurrences(of: "\"", with: "\"\"") + "\"")
        }
        let escaped = phrase.replacingOccurrences(of: "\\", with: "\\\\")
            .replacingOccurrences(of: "%", with: "\\%").replacingOccurrences(of: "_", with: "\\_")
        return ("FROM messages m WHERE m.text LIKE ?1 ESCAPE '\\'", "%" + escaped + "%")
    }

    public var count: Int { count("SELECT COUNT(*) FROM messages") }

    // MARK: - SQLite plumbing

    private static let transient = unsafeBitCast(-1, to: sqlite3_destructor_type.self)

    private static func message(_ db: OpaquePointer?) -> String {
        db.flatMap { sqlite3_errmsg($0) }.map { String(cString: $0) } ?? "no database"
    }

    @discardableResult
    private func exec(_ sql: String, quiet: Bool = false) -> Bool {
        guard sqlite3_exec(db, sql, nil, nil, nil) == SQLITE_OK else {
            noteDamage()
            if quiet { return false }
            Self.log.error("idfon messages db: \(String(sql.prefix(40)), privacy: .public)… failed: \(Self.message(self.db), privacy: .public)")
            return false
        }
        return true
    }

    private func prepare(_ sql: String) -> OpaquePointer? {
        var statement: OpaquePointer?
        guard sqlite3_prepare_v2(db, sql, -1, &statement, nil) == SQLITE_OK else {
            noteDamage()
            Self.log.error("idfon messages db: prepare failed: \(Self.message(self.db), privacy: .public)")
            return nil
        }
        return statement
    }

    /// The schema version; nil if it can't be read. A file without a number
    /// is a new one, at the current version (nothing to change); one whose
    /// making was cut short (builds before 2026-12-23 numbered it last); or
    /// the first shape, never numbered. Its columns tell.
    private var version: Int? {
        guard let number = number("PRAGMA user_version") else { return nil }
        guard number == 0 else { return Int(number) }
        guard let columns = self.number("SELECT COUNT(*) FROM pragma_table_info('messages')") else { return nil }
        switch columns {
        case 5: return 1
        case 6: return 2
        default: return Self.schemaVersion
        }
    }

    /// The first column of `sql`'s first row; nil if it can't be read.
    private func number(_ sql: String) -> Int64? {
        guard let statement = prepare(sql) else { return nil }
        defer { sqlite3_finalize(statement) }
        return step(statement) == SQLITE_ROW ? sqlite3_column_int64(statement, 0) : nil
    }

    /// Binds `values` to ?1, ?2, … in order: Strings as text, Int64s as
    /// integers.
    private func bind(_ statement: OpaquePointer?, _ values: [any Sendable]) {
        for (index, value) in values.enumerated() {
            let slot = Int32(index + 1)
            switch value {
            case let text as String: sqlite3_bind_text(statement, slot, text, -1, Self.transient)
            case let number as Int64: sqlite3_bind_int64(statement, slot, number)
            default: preconditionFailure("MessageDatabase can't bind \(type(of: value))")
            }
        }
    }

    private func count(_ sql: String, bind values: [any Sendable] = []) -> Int {
        guard let statement = prepare(sql) else { return 0 }
        defer { sqlite3_finalize(statement) }
        bind(statement, values)
        return step(statement) == SQLITE_ROW ? Int(sqlite3_column_int64(statement, 0)) : 0
    }

    /// A text column; empty for NULL, which only a damaged file holds.
    private static func text(_ statement: OpaquePointer?, _ column: Int32) -> String {
        sqlite3_column_text(statement, column).map { String(cString: $0) } ?? ""
    }

    /// The row at the statement's current step: columns id, chat, ts, body,
    /// text.
    private static func row(_ statement: OpaquePointer?) -> Row {
        let id = Self.text(statement, 0)
        let chat = Self.text(statement, 1)
        let ts = sqlite3_column_double(statement, 2)
        let count = Int(sqlite3_column_bytes(statement, 3))
        let body = sqlite3_column_blob(statement, 3).map { Data(bytes: $0, count: count) } ?? Data()
        let text = sqlite3_column_text(statement, 4).map { String(cString: $0) }
        return Row(id: id, chat: chat, timestamp: Date(timeIntervalSince1970: ts), body: body, text: text)
    }

    private func rows(_ sql: String, bind values: [any Sendable] = []) -> [Row] {
        guard let statement = prepare(sql) else { return [] }
        defer { sqlite3_finalize(statement) }
        bind(statement, values)
        var result: [Row] = []
        while step(statement) == SQLITE_ROW { result.append(Self.row(statement)) }
        return result
    }

    /// `rows`, each with its seq (the sixth column).
    private func sequencedRows(_ sql: String, bind values: [any Sendable]) -> [(seq: Int64, row: Row)] {
        guard let statement = prepare(sql) else { return [] }
        defer { sqlite3_finalize(statement) }
        bind(statement, values)
        var result: [(seq: Int64, row: Row)] = []
        while step(statement) == SQLITE_ROW {
            result.append((sqlite3_column_int64(statement, 5), Self.row(statement)))
        }
        return result
    }
}
