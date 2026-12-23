import SQLite3
import XCTest
@testable import IdfonStore

/// The SQLite message log: rows written as messages change, kept in log
/// order across updates and reopening, searched, and windowed.
final class MessageDatabaseTests: XCTestCase {
    private var url: URL!

    override func setUp() {
        super.setUp()
        url = FileManager.default.temporaryDirectory
            .appendingPathComponent("messages-\(UUID().uuidString)/messages.sqlite")
    }

    override func tearDown() {
        try? FileManager.default.removeItem(at: url.deletingLastPathComponent())
        super.tearDown()
    }

    private func row(_ id: String, chat: String = "bob", at seconds: TimeInterval = 0, _ body: String = "{}") -> MessageDatabase.Row {
        MessageDatabase.Row(id: id, chat: chat, timestamp: Date(timeIntervalSince1970: 1_800_000_000 + seconds), body: Data(body.utf8))
    }

    func testRowsKeepLogOrderAcrossUpdatesAndReopening() throws {
        var db = try XCTUnwrap(MessageDatabase(url: url))
        XCTAssertTrue(db.apply(rows: [row("a"), row("b"), row("c")], deletes: []))
        // Updating "a" keeps its place; a new row goes last.
        XCTAssertTrue(db.apply(rows: [row("a", "{\"edited\":true}"), row("d")], deletes: ["b"]))
        db = try XCTUnwrap(MessageDatabase(url: url))
        XCTAssertEqual(db.all().map(\.id), ["a", "c", "d"])
        XCTAssertEqual(String(decoding: db.all()[0].body, as: UTF8.self), "{\"edited\":true}")
        XCTAssertEqual(db.count, 3)
    }

    // MARK: - Older, newer and damaged files

    private var folder: URL { url.deletingLastPathComponent() }

    private func files() -> [String] {
        ((try? FileManager.default.contentsOfDirectory(atPath: folder.path)) ?? [])
            .filter { !$0.hasSuffix("-wal") && !$0.hasSuffix("-shm") }.sorted()
    }

    /// Runs `sql` on the file at `file` (the test's own, unless named).
    private func run(_ sql: String, on file: URL? = nil) throws {
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        var db: OpaquePointer?
        defer { sqlite3_close(db) }
        XCTAssertEqual(sqlite3_open((file ?? url).path, &db), SQLITE_OK)
        XCTAssertEqual(sqlite3_exec(db, sql, nil, nil, nil), SQLITE_OK, String(cString: sqlite3_errmsg(db)))
    }

    /// Overwrites the first page of the closed file that holds `text`.
    private func damagePage(holding text: String) throws {
        let page = 4096
        var bytes = try Data(contentsOf: url)
        let at = try XCTUnwrap(bytes.range(of: Data(text.utf8))).lowerBound / page * page
        bytes.replaceSubrange(at..<at + page, with: Data(repeating: 0xFF, count: page))
        try bytes.write(to: url)
    }

    /// The table as each earlier version made it (idfon-ios, 2026-11-24).
    private static let olderShapes: [(version: Int, sql: String)] = [
        (1, """
            CREATE TABLE messages (id TEXT PRIMARY KEY, chat TEXT NOT NULL, ts REAL NOT NULL, seq INTEGER NOT NULL, body BLOB NOT NULL);
            CREATE INDEX messages_seq ON messages(seq);
            CREATE INDEX messages_chat_ts ON messages(chat, ts);
            INSERT INTO messages VALUES ('a', 'bob', 1800000000, 1, '{"old":1}'), ('b', 'bob', 1800000001, 2, '{"old":2}');
            """),
        (2, """
            CREATE VIRTUAL TABLE messages_fts USING fts5(text, content='messages', content_rowid='rowid', tokenize='trigram');
            CREATE TABLE messages (id TEXT PRIMARY KEY, chat TEXT NOT NULL, ts REAL NOT NULL, seq INTEGER NOT NULL, body BLOB NOT NULL, text TEXT);
            CREATE INDEX messages_seq ON messages(seq);
            CREATE INDEX messages_chat_ts ON messages(chat, ts);
            CREATE TRIGGER messages_ai AFTER INSERT ON messages BEGIN
                INSERT INTO messages_fts(rowid, text) VALUES (new.rowid, new.text);
            END;
            CREATE TRIGGER messages_ad AFTER DELETE ON messages BEGIN
                INSERT INTO messages_fts(messages_fts, rowid, text) VALUES ('delete', old.rowid, old.text);
            END;
            CREATE TRIGGER messages_au AFTER UPDATE ON messages BEGIN
                INSERT INTO messages_fts(messages_fts, rowid, text) VALUES ('delete', old.rowid, old.text);
                INSERT INTO messages_fts(rowid, text) VALUES (new.rowid, new.text);
            END;
            INSERT INTO messages VALUES ('a', 'bob', 1800000000, 1, '{"old":1}', 'dinner at noon'), ('b', 'bob', 1800000001, 2, '{"old":2}', NULL);
            PRAGMA user_version = 2;
            """),
    ]

    /// An app update must never cost a message: every shape a build has
    /// written opens with its rows, which then update, search and delete.
    func testEveryOlderShapeKeepsItsMessages() throws {
        XCTAssertEqual(Self.olderShapes.map(\.version), Array(1..<MessageDatabase.schemaVersion),
                       "a new schema version needs a step, and the shape it leaves here")
        for shape in Self.olderShapes {
            try? FileManager.default.removeItem(at: folder)
            try run(shape.sql)
            var db = try XCTUnwrap(MessageDatabase(url: url), "version \(shape.version)")
            XCTAssertFalse(db.lostMessages)
            XCTAssertEqual(db.all().map(\.id), ["a", "b"], "version \(shape.version)")
            XCTAssertEqual(db.all().map { String(decoding: $0.body, as: UTF8.self) }, ["{\"old\":1}", "{\"old\":2}"])
            if shape.version >= 2 { XCTAssertEqual(db.search("dinner").map(\.id), ["a"]) }
            var edited = row("a", "{\"edited\":true}")
            edited.text = "lunch at noon"
            edited.pending = true
            XCTAssertTrue(db.apply(rows: [edited, row("c", at: 9)], deletes: ["b"]))
            db = try XCTUnwrap(MessageDatabase(url: url))
            XCTAssertEqual(db.all().map(\.id), ["a", "c"])
            XCTAssertEqual(db.search("lunch").map(\.id), ["a"])
            XCTAssertTrue(db.search("dinner").isEmpty)
            XCTAssertEqual(files(), ["messages.sqlite"], "nothing was set aside")
        }
    }

    /// A build older than the database (TestFlight goes back too) starts a
    /// new one and keeps the other; a build that knows the version puts its
    /// messages back in front of the ones written since.
    func testAnUnknownVersionIsSetAsideAndPutBack() throws {
        var db: MessageDatabase? = MessageDatabase(url: url)
        XCTAssertEqual(db?.apply(rows: [row("a", "{\"n\":\"old\"}"), row("b"), row("c")], deletes: []), true)
        db = nil
        try run("PRAGMA user_version = 9")

        db = try XCTUnwrap(MessageDatabase(url: url))
        XCTAssertEqual(db?.count, 0)
        XCTAssertEqual(db?.lostMessages, false)
        XCTAssertEqual(files(), ["messages.sqlite", "messages.v9.sqlite"])
        // The daemon replays "b"; "d" is new.
        var again = row("b", "{\"n\":\"new\"}")
        again.text = "seen again"
        XCTAssertEqual(db?.apply(rows: [again, row("d")], deletes: []), true)
        // Still not known: it stays.
        db = nil
        db = try XCTUnwrap(MessageDatabase(url: url))
        XCTAssertEqual(db?.all().map(\.id), ["b", "d"])
        XCTAssertEqual(files(), ["messages.sqlite", "messages.v9.sqlite"])
        db = nil

        // "A build that knows 9" is this one, with the file named for a
        // version it reads.
        let known = MessageDatabase.schemaVersion
        try run("PRAGMA user_version = \(known)", on: folder.appendingPathComponent("messages.v9.sqlite"))
        try FileManager.default.moveItem(at: folder.appendingPathComponent("messages.v9.sqlite"),
                                         to: folder.appendingPathComponent("messages.v\(known).sqlite"))
        let back = try XCTUnwrap(MessageDatabase(url: url))
        XCTAssertEqual(back.all().map(\.id), ["a", "b", "c", "d"])
        XCTAssertEqual(back.row(id: "b").map { String(decoding: $0.body, as: UTF8.self) }, "{\"n\":\"new\"}")
        XCTAssertEqual(back.search("seen again").map(\.id), ["b"])
        XCTAssertEqual(files(), ["messages.sqlite"])
        XCTAssertTrue(back.apply(rows: [row("e")], deletes: []))
        XCTAssertEqual(back.all().last?.id, "e")
    }

    /// An older file set aside by a build that lacked its step comes back
    /// through the steps this one has.
    func testAnOlderFileSetAsideComesBackThroughItsSteps() throws {
        try run(Self.olderShapes[1].sql, on: folder.appendingPathComponent("messages.v2.sqlite"))
        let db = try XCTUnwrap(MessageDatabase(url: url))
        XCTAssertEqual(db.all().map(\.id), ["a", "b"])
        XCTAssertEqual(db.search("dinner").map(\.id), ["a"])
        XCTAssertEqual(files(), ["messages.sqlite"])
    }

    /// Not a database at all: set aside as it is, and a new one works.
    func testAFileThatIsNoDatabaseIsSetAside() throws {
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        let junk = Data(repeating: 0x5A, count: 8192)
        try junk.write(to: url)
        var db = try XCTUnwrap(MessageDatabase(url: url))
        XCTAssertTrue(db.lostMessages, "the person is told")
        XCTAssertEqual(files(), ["messages.damaged.sqlite", "messages.sqlite"])
        XCTAssertEqual(try Data(contentsOf: folder.appendingPathComponent("messages.damaged.sqlite")), junk)
        XCTAssertTrue(MessageDatabase.isDamagedCopy("messages.damaged.sqlite"))
        XCTAssertFalse(MessageDatabase.isDamagedCopy("messages.v9.sqlite"))
        XCTAssertFalse(MessageDatabase.isDamagedCopy("messages.sqlite"))
        XCTAssertTrue(db.apply(rows: [row("a")], deletes: []))
        db = try XCTUnwrap(MessageDatabase(url: url))
        XCTAssertFalse(db.lostMessages, "once")
        XCTAssertEqual(db.all().map(\.id), ["a"])
    }

    /// Damage in the middle, found by a read: what is before and after it
    /// moves to the new file, in order, and saves work again. Two damaged
    /// files are kept, not more.
    func testADamagedFileKeepsWhatCanBeRead() throws {
        for round in 1...4 {
            try? FileManager.default.removeItem(at: url)
            var db: MessageDatabase? = MessageDatabase(url: url)
            let body = "{\"text\":\"" + String(repeating: "x", count: 900) + "\"}"
            XCTAssertEqual(db?.apply(rows: (0..<400).map { row(String(format: "m%03d", $0), at: Double($0), body) }, deletes: []), true)
            db = nil
            try damagePage(holding: "m200") // in the middle of the table

            let damaged = try XCTUnwrap(MessageDatabase(url: url))
            _ = damaged.all()
            _ = damaged.rows(inChat: "bob")
            XCTAssertTrue(damaged.isDamaged || damaged.lostMessages)
            if !damaged.lostMessages { XCTAssertTrue(damaged.replaceDamaged()) }
            XCTAssertTrue(damaged.lostMessages)
            XCTAssertFalse(damaged.isDamaged)
            let ids = damaged.all().map(\.id)
            XCTAssertEqual(ids, ids.sorted())
            XCTAssertGreaterThan(ids.count, 350, "round \(round)")
            XCTAssertLessThan(ids.count, 400)
            XCTAssertEqual(ids.first, "m000")
            XCTAssertEqual(ids.last, "m399")
            XCTAssertTrue(damaged.apply(rows: [row("n")], deletes: []))
            XCTAssertEqual(damaged.all().last?.id, "n")
            XCTAssertEqual(files().filter(MessageDatabase.isDamagedCopy).count, min(round, 2))
        }
    }

    /// Damage in the search index alone, which SQLite calls the same: every
    /// message is there afterwards, found again, and nobody is told of a loss.
    func testADamagedSearchIndexLosesNothing() throws {
        var db: MessageDatabase? = MessageDatabase(url: url)
        var rows = (0..<50).map { row("m\($0)", at: Double($0)) }
        for index in rows.indices { rows[index].text = "message number \(index)" }
        XCTAssertEqual(db?.apply(rows: rows, deletes: []), true)
        db = nil
        // The page of the index's first trigram, " 10".
        try damagePage(holding: "0 10")
        let damaged = try XCTUnwrap(MessageDatabase(url: url))
        _ = damaged.search("number 7")
        XCTAssertTrue(damaged.isDamaged)
        XCTAssertTrue(damaged.replaceDamaged())
        XCTAssertFalse(damaged.lostMessages)
        XCTAssertEqual(damaged.count, 50)
        XCTAssertEqual(damaged.search("number 7").map(\.id), ["m7"])
    }

    /// Any other reason a file can't be opened leaves it exactly as it is:
    /// another connection's lock, or no permission to read it (every file,
    /// before the first unlock after a restart).
    func testALockedOrForbiddenFileIsLeftAlone() throws {
        var db: MessageDatabase? = MessageDatabase(url: url)
        XCTAssertEqual(db?.apply(rows: [row("a")], deletes: []), true)
        db = nil
        var other: OpaquePointer?
        XCTAssertEqual(sqlite3_open(url.path, &other), SQLITE_OK)
        XCTAssertEqual(sqlite3_exec(other, "BEGIN IMMEDIATE", nil, nil, nil), SQLITE_OK)
        XCTAssertNil(MessageDatabase(url: url))
        XCTAssertEqual(files(), ["messages.sqlite"])
        XCTAssertEqual(sqlite3_exec(other, "COMMIT", nil, nil, nil), SQLITE_OK)
        sqlite3_close(other)

        try FileManager.default.setAttributes([.posixPermissions: 0], ofItemAtPath: url.path)
        XCTAssertNil(MessageDatabase(url: url))
        XCTAssertEqual(files(), ["messages.sqlite"])
        try FileManager.default.setAttributes([.posixPermissions: 0o600], ofItemAtPath: url.path)
        db = try XCTUnwrap(MessageDatabase(url: url))
        XCTAssertEqual(db?.all().map(\.id), ["a"])
        XCTAssertEqual(db?.lostMessages, false)
    }

    func testOneChatsRowsAreItsOwnOldestFirst() throws {
        let db = try XCTUnwrap(MessageDatabase(url: url))
        db.apply(rows: [row("1", chat: "bob", at: 30), row("2", chat: "room", at: 10), row("3", chat: "bob", at: 20)], deletes: [])
        XCTAssertEqual(db.rows(inChat: "bob").map(\.id), ["3", "1"])
        XCTAssertEqual(db.rows(inChat: "room").map(\.id), ["2"])
        XCTAssertTrue(db.rows(inChat: "nobody").isEmpty)
    }

    func testSearchFindsSubstringsIgnoringCaseAndAccents() throws {
        let db = try XCTUnwrap(MessageDatabase(url: url))
        func text(_ id: String, _ chat: String, _ text: String?, at seconds: TimeInterval) -> MessageDatabase.Row {
            var r = row(id, chat: chat, at: seconds)
            r.text = text
            return r
        }
        db.apply(rows: [
            text("1", "bob", "Dinner at Ristorante Luigi's café?", at: 1),
            text("2", "room", "점심 먹었어요", at: 2),
            text("3", "bob", "100% sure, see file_name.txt", at: 3),
            text("4", "bob", nil, at: 4),            // a system line: never found
            text("5", "zoe", "Luigi said \"yes\"", at: 5),
        ], deletes: [])
        XCTAssertEqual(db.search("uigi").map(\.id), ["5", "1"], "substring, newest first")
        XCTAssertEqual(db.search("CAFE").map(\.id), ["1"], "case and accents")
        XCTAssertEqual(db.search("먹었").map(\.id), ["2"], "two characters scan the text")
        XCTAssertEqual(db.search("uigi", inChat: "bob").map(\.id), ["1"], "one chat")
        XCTAssertEqual(db.search("0%").map(\.id), ["3"], "LIKE wildcards are literal")
        XCTAssertEqual(db.search("e_n").map(\.id), ["3"], "an underscore is literal")
        XCTAssertEqual(db.search("\"yes\"").map(\.id), ["5"], "quotes are literal")
        XCTAssertTrue(db.search("nothing like this").isEmpty)
        // The index follows updates and deletes.
        db.apply(rows: [text("1", "bob", "Lunch at noon", at: 1)], deletes: ["5"])
        XCTAssertTrue(db.search("uigi").isEmpty)
        XCTAssertEqual(db.search("noon").map(\.id), ["1"])
    }

    func testWindowKeepsRecentRowsPerChatAndEveryPendingOne() throws {
        let db = try XCTUnwrap(MessageDatabase(url: url))
        var rows = (0..<10).map { row("a\($0)", chat: "a", at: Double($0)) }
        rows[1].pending = true                      // an old message still waiting
        rows += (0..<3).map { row("b\($0)", chat: "b", at: Double(100 + $0)) }
        rows[11].merged = ["e1", "e2"]
        db.apply(rows: rows, deletes: [])
        XCTAssertEqual(db.window(perChat: 4).map(\.id), ["a1", "a6", "a7", "a8", "a9", "b0", "b1", "b2"])
        // Only "a" has rows older than its window; they start below a6.
        XCTAssertEqual(db.floors(perChat: 4), ["a": try XCTUnwrap(db.seq(of: "a6"))])
        XCTAssertEqual(db.history(ofChat: "a").map(\.id), (0..<10).map { "a\($0)" })
        let keys = db.keys()
        XCTAssertEqual(keys.count, 13)
        XCTAssertEqual(keys.first { $0.id == "b1" }?.merged, ["e1", "e2"])
    }

    /// A chat's older history reads back a page at a time, newest pages
    /// first, until its start; or at once from a message down.
    func testPagesWalkBackToTheChatsStart() throws {
        let db = try XCTUnwrap(MessageDatabase(url: url))
        // Interleaved with another chat, so seqs in "a" aren't contiguous.
        db.apply(rows: (0..<10).flatMap { [row("a\($0)", chat: "a", at: Double($0)), row("z\($0)", chat: "z", at: Double($0))] },
                 deletes: [])
        let floor = try XCTUnwrap(db.floors(perChat: 3)["a"])
        XCTAssertEqual(floor, db.seq(of: "a7"))
        let first = db.page(ofChat: "a", before: floor, limit: 3)
        XCTAssertEqual(first.rows.map(\.id), ["a4", "a5", "a6"])
        XCTAssertEqual(first.floor, db.seq(of: "a4"))
        let second = db.page(ofChat: "a", before: try XCTUnwrap(first.floor), limit: 3)
        XCTAssertEqual(second.rows.map(\.id), ["a1", "a2", "a3"])
        let last = db.page(ofChat: "a", before: try XCTUnwrap(second.floor), limit: 3)
        XCTAssertEqual(last.rows.map(\.id), ["a0"])
        XCTAssertNil(last.floor, "nothing older")
        // Exactly a page left: still the start.
        XCTAssertNil(db.page(ofChat: "a", before: try XCTUnwrap(db.seq(of: "a3")), limit: 3).floor)
        // All of it at once.
        let rest = db.page(ofChat: "a", before: floor, limit: .max)
        XCTAssertEqual(rest.rows.map(\.id), (0..<7).map { "a\($0)" })
        XCTAssertNil(rest.floor)
        XCTAssertEqual(db.row(id: "a3")?.chat, "a")
        XCTAssertNil(db.row(id: "nope"))

        // Opening at a2: every row from it down to the window.
        let opened = try XCTUnwrap(db.page(ofChat: "a", from: "a2", before: floor))
        XCTAssertEqual(opened.rows.map(\.id), ["a2", "a3", "a4", "a5", "a6"])
        XCTAssertEqual(opened.floor, db.seq(of: "a2"))
        XCTAssertNil(try XCTUnwrap(db.page(ofChat: "a", from: "a0", before: floor)).floor)
        XCTAssertNil(db.page(ofChat: "a", from: "z2", before: floor), "another chat's row")
        let above = try XCTUnwrap(db.page(ofChat: "a", from: "a8", before: floor))
        XCTAssertTrue(above.rows.isEmpty, "already above the floor")
        XCTAssertEqual(above.floor, floor)
        XCTAssertNil(db.seq(of: "a2", inChat: "z"))
    }

    /// An old message found by what its body says, newest first, below a
    /// point; and a chat removed whole.
    func testLastRowAndDeleteChat() throws {
        let db = try XCTUnwrap(MessageDatabase(url: url))
        db.apply(rows: [row("1", chat: "a", "{\"k\":\"x\"}"), row("2", chat: "a", "{\"k\":\"x\"}"),
                        row("3", chat: "a", "{\"k\":\"y\"}"), row("4", chat: "b", "{\"k\":\"x\"}")], deletes: [])
        func says(_ k: String) -> (MessageDatabase.Row) -> Bool {
            { String(decoding: $0.body, as: UTF8.self).contains("\"\(k)\"") }
        }
        var read = 0
        XCTAssertEqual(db.lastRow(inChat: "a", where: { read += 1; return says("x")($0) })?.id, "2")
        XCTAssertEqual(read, 2, "stops at the first match")
        XCTAssertEqual(db.lastRow(inChat: "a", before: try XCTUnwrap(db.seq(of: "2")), where: says("x"))?.id, "1")
        XCTAssertNil(db.lastRow(inChat: "a", where: says("z")))
        XCTAssertTrue(db.deleteChat("a"))
        XCTAssertEqual(db.all().map(\.id), ["4"])
    }

    func testChatsMatchingAPhraseSearchEveryRow() throws {
        let db = try XCTUnwrap(MessageDatabase(url: url))
        func text(_ id: String, _ chat: String, _ text: String) -> MessageDatabase.Row {
            var r = row(id, chat: chat)
            r.text = text
            return r
        }
        db.apply(rows: [text("1", "bob", "see you at the café"), text("2", "room", "Cafe?"),
                        text("3", "zoe", "lunch"), text("4", "bob", "Café again"), text("5", "kim", "먹었어요")], deletes: [])
        XCTAssertEqual(db.chats(matching: "cafe"), ["bob", "room"])
        XCTAssertEqual(db.chats(matching: "먹었"), ["kim"])
        XCTAssertTrue(db.chats(matching: "dinner").isEmpty)
    }

    /// A migration-sized write: 50,000 rows in one transaction.
    func testFiftyThousandRowsWriteQuickly() throws {
        let db = try XCTUnwrap(MessageDatabase(url: url))
        let rows = (0..<50_000).map { row("m\($0)", chat: "c\($0 % 500)", at: Double($0), "{\"text\":\"message \($0)\"}") }
        let started = Date()
        XCTAssertTrue(db.apply(rows: rows, deletes: []))
        let elapsed = Date().timeIntervalSince(started)
        XCTAssertLessThan(elapsed, 3, "writing 50k rows took \(elapsed) s")
        XCTAssertEqual(db.count, 50_000)
        XCTAssertEqual(db.rows(inChat: "c7").count, 100)
    }
}
