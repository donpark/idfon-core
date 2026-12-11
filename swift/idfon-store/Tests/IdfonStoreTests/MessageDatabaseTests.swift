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

    /// A file the store can't read is left alone: never dropped or replaced.
    func testAnUnreadableFileIsLeftAlone() throws {
        try FileManager.default.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
        let junk = Data(repeating: 0x5A, count: 8192)
        try junk.write(to: url)
        XCTAssertNil(MessageDatabase(url: url))
        XCTAssertEqual(try Data(contentsOf: url), junk)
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
