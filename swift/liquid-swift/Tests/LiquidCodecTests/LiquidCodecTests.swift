import CryptoKit
import Foundation
import XCTest

@testable import LiquidCodec

final class LiquidCodecTests: XCTestCase {
    func testPackerRoundTripsEveryCodeValue() {
        for start in stride(from: Int32(0), to: 2016, by: 12) {
            let codes = (0..<12).map { min(2015, start + Int32($0)) }
            let packet = CodePacker.pack(codes)
            XCTAssertEqual(packet.count, 17)
            XCTAssertEqual(CodePacker.unpack(packet), codes)
        }
    }

    func testFsqLatentsRoundTripToCodes() {
        let codes: [Int32] = [0, 1, 7, 8, 55, 56, 335, 336, 1000, 2015, 42, 1234]
        var latents = [Float](repeating: 0, count: 48)
        latents.withUnsafeMutableBufferPointer { FSQ.latents(codes: codes, into: $0.baseAddress!) }
        // Latents are exact level centers in [-1, 1]; scaled back to pre-tanh space they re-quantize to the codes.
        let preTanh = (0..<48).map { i -> Float in
            let level = Double(FSQ.levels[i % 4])
            let half = Double(FSQ.levels[i % 4] / 2)
            let halfLevels = (level - 1) * (1 + 1e-3) / 2
            let offset = FSQ.levels[i % 4] % 2 == 0 ? 0.5 : 0.0
            let bounded = Double(latents[i]) * half
            return Float(atanh((bounded + offset) / halfLevels) - atanh(offset / halfLevels))
        }
        XCTAssertEqual(preTanh.withUnsafeBufferPointer { FSQ.codes(latents: $0.baseAddress!) }, codes)
    }

    /// A pack file of the wrong size is an error the caller reports, not a trap at every launch.
    func testAWrongSizeSynthHeadThrows() throws {
        let rows = 2 * LiquidCodec.bins
        let bytes = (rows * LiquidCodec.hidden + rows) * MemoryLayout<Float>.size
        for wrong in [0, 1, bytes - 4, bytes - 1, bytes + 4] {
            XCTAssertThrowsError(try LiquidModels.synthHead(Data(count: wrong)), "\(wrong) bytes") { error in
                guard case LiquidError.badPack = error else { return XCTFail("\(error)") }
                XCTAssertNotNil(error.localizedDescription.range(of: "synth_head.f32.bin"))
            }
        }
        let head = try LiquidModels.synthHead(Data(count: bytes))
        XCTAssertEqual(head.weight.count, rows * LiquidCodec.hidden)
        XCTAssertEqual(head.bias.count, rows)
    }

    /// Packets carry copies of up to three earlier frames, newest first; a stream's first packets carry what exists.
    /// A one-copy packet (what builds before 2026-12-20 send) rebuilds only the frame right before it.
    func testModelIDNamesOnlyTheModelsLoaded() {
        typealias File = LiquidModelStore.Manifest.File
        let models = [
            File(path: "LiquidEncoder-W8.mlmodelc/weights/weight.bin", size: 10, sha256: "AA"),
            File(path: "LiquidDecoder-C24.mlmodelc/coremldata.bin", size: 10, sha256: "bb"),
            File(path: "synth_head.f32.bin", size: 10, sha256: "cc"),
        ]
        let license = File(path: "LICENSE", size: 1, sha256: "dd")
        let id = LiquidModelStore.modelID(of: .init(built: 1, files: models + [license]))
        XCTAssertNotNil(id)
        XCTAssertEqual(LiquidModelStore.modelID(of: .init(built: 2, files: [license] + models.reversed())), id,
                       "order, build time and other files don't change it")
        let retrained = [File(path: "synth_head.f32.bin", size: 10, sha256: "ee")] + models.dropLast()
        XCTAssertNotEqual(LiquidModelStore.modelID(of: .init(built: 1, files: retrained)), id)
        XCTAssertNil(LiquidModelStore.modelID(of: .init(built: 1, files: [license])))
        let allowed = CharacterSet(charactersIn: "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789.-_")
        XCTAssertTrue(id!.count <= 64 && id!.unicodeScalars.allSatisfy(allowed.contains), "media_liquid_set_model takes it")
    }

    func testPacketCopiesLayout() {
        let frames = (0..<6).map { k in [UInt8](repeating: UInt8(k + 1), count: CodePacker.bytesPerFrame) }
        var earlier: [[UInt8]] = []
        var packets: [[UInt8]] = []
        for frame in frames {
            packets.append(PacketCopies.packet(frame, earlier: earlier))
            earlier = Array(([frame] + earlier).prefix(PacketCopies.calls))
        }
        XCTAssertEqual(packets.map(\.count), [17, 34, 51, 68, 68, 68])
        for (k, packet) in packets.enumerated() {
            XCTAssertEqual(Array(packet.prefix(17)), frames[k])
            for back in 1...4 {
                XCTAssertEqual(PacketCopies.copy(in: packet, framesBack: back), back <= min(k, 3) ? frames[k - back] : nil)
            }
            XCTAssertNil(PacketCopies.copy(in: packet, framesBack: 0))
        }
        let old = frames[3] + frames[2]
        XCTAssertEqual(PacketCopies.copy(in: old, framesBack: 1), frames[2])
        XCTAssertNil(PacketCopies.copy(in: old, framesBack: 2))
        XCTAssertEqual(PacketCopies.bitrate(copies: 3), 6800)
        XCTAssertEqual(PacketCopies.bitrate(copies: 1), 3400)
    }

    /// The C callback set, driven the way crates/iroh-c-ffi/src/liquid.rs drives it: three packets in a row lost and
    /// rebuilt from the copies the next one carries decode as if none were lost. Needs the models:
    /// A pack's manifest is unsigned: it must not name a file outside the pack, nor crash the app.
    func testAManifestCannotReachOutsideThePack() throws {
        typealias File = LiquidModelStore.Manifest.File
        let hash = String(repeating: "a", count: 64)
        func passes(_ files: [File]) -> Bool {
            (try? LiquidModelStore.Manifest(built: 1, files: files).check()) != nil
        }
        XCTAssertTrue(passes([
            File(path: "LiquidEncoder-W8.mlmodelc/weights/weight.bin", size: 10, sha256: hash),
            File(path: "synth_head.f32.bin", size: 0, sha256: hash.uppercased()),
        ]))
        for path in ["../x", "a/../../x", "/etc/x", "a//b", "a/", "", ".", "a/./b", "pack.json", "Pack.JSON", "a\\b",
                     "a\u{0}b", "a b", "\u{202E}a", String(repeating: "a", count: 600)] {
            XCTAssertFalse(passes([File(path: path, size: 1, sha256: hash)]), path)
        }
        XCTAssertFalse(passes([File(path: "a", size: 1, sha256: hash), File(path: "A", size: 1, sha256: hash)]))
        XCTAssertFalse(passes([File(path: "a", size: -1, sha256: hash)]))
        XCTAssertFalse(passes([File(path: "a", size: 1, sha256: "../" + hash.dropFirst(3))]))
        XCTAssertFalse(passes([File(path: "a", size: .max, sha256: hash), File(path: "b", size: .max, sha256: hash)]))
    }

    /// LIQUID_MODELS=<dir with the .mlmodelc files> swift test
    func testCallbacksRoundTripAndRecover() throws {
        guard let dir = ProcessInfo.processInfo.environment["LIQUID_MODELS"] else {
            throw XCTSkip("set LIQUID_MODELS to the models directory")
        }
        let codec = try LiquidCallCodec.load(from: URL(fileURLWithPath: dir))
        let cb = codec.callbacks
        XCTAssertEqual(cb.bitrate, 6800)
        let enc = try XCTUnwrap(cb.encoderNew(cb.context))
        defer { cb.encoderFree(enc) }
        var packets: [[UInt8]] = []
        for k in 0..<12 {
            let pcm = (0..<1920).map { n in Float(sin(Double(k * 1920 + n) * 2 * .pi * 220 / 24000) * 0.3) }
            var out = [UInt8](repeating: 0, count: 256)
            let n = pcm.withUnsafeBufferPointer { p in
                out.withUnsafeMutableBufferPointer { cb.encode(enc, p.baseAddress, 1920, $0.baseAddress, 256) }
            }
            XCTAssertEqual(n, Int32(17 * (1 + min(k, 3))))
            packets.append(Array(out.prefix(Int(n))))
        }
        /// Every frame decoded, with `lost` packets rebuilt from the packet after the run.
        func play(lost: Set<Int>) throws -> [[Float]] {
            let dec = try XCTUnwrap(cb.decoderNew(cb.context))
            defer { cb.decoderFree(dec) }
            return packets.indices.map { k in
                var pcm = [Float](repeating: 0, count: 1920)
                let n: Int32
                if lost.contains(k) {
                    let next = (k...).first { !lost.contains($0) }!
                    n = packets[next].withUnsafeBufferPointer { p in
                        pcm.withUnsafeMutableBufferPointer {
                            cb.recover(dec, p.baseAddress, p.count, UInt32(next - k), $0.baseAddress, 1920)
                        }
                    }
                } else {
                    n = packets[k].withUnsafeBufferPointer { p in
                        pcm.withUnsafeMutableBufferPointer { cb.decode(dec, p.baseAddress, p.count, $0.baseAddress, 1920) }
                    }
                }
                XCTAssertEqual(n, 1920)
                return pcm
            }
        }
        let clean = try play(lost: [])
        XCTAssertFalse(clean.joined().contains { !$0.isFinite }, "every sample is a number")
        let energy = clean.dropFirst(3).joined().reduce(0) { $0 + $1 * $1 }
        XCTAssertGreaterThan(energy, 10, "a 220 Hz tone should decode to audible output")
        let rebuilt = try play(lost: [5, 6, 7])
        for k in packets.indices {
            let diff = zip(clean[k], rebuilt[k]).map { abs($0 - $1) }.max()!
            XCTAssertLessThan(diff, 1e-3, "frame \(k) differs from the lossless decode")
        }
        // A run longer than the copies conceals its first frame: that one cannot match.
        let longer = try play(lost: [4, 5, 6, 7])
        XCTAssertGreaterThan(zip(clean[4], longer[4]).map { abs($0 - $1) }.max()!, 1e-3)
    }
}

final class LiquidModelStoreTests: XCTestCase {
    /// Installs from the live edge pack into a temp dir, then loads it. Network + 150 MB: opt in with
    /// LIQUID_PACK_TEST=1 (LIQUID_PACK_URL overrides the pack).
    func testInstallFromPackThenServiceLoads() async throws {
        guard ProcessInfo.processInfo.environment["LIQUID_PACK_TEST"] == "1" else {
            throw XCTSkip("set LIQUID_PACK_TEST=1 to download the pack")
        }
        let base = ProcessInfo.processInfo.environment["LIQUID_PACK_URL"].flatMap(URL.init(string:))
            ?? LiquidModelStore.defaultPackURL
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("liquid-pack-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: dir) }
        let states = StateLog()
        let service = LiquidCodecService(base: base, directory: dir, onReady: { _ in }, onState: { states.append($0) })
        let codec = try await service.ready()
        XCTAssertTrue(LiquidModelStore.isInstalled(at: dir))
        XCTAssertNotNil(LiquidModelStore.installedManifest(at: dir))
        XCTAssertEqual(codec.bitrate, 6800)
        let seen = states.all
        XCTAssertTrue(seen.contains { if case .downloading = $0 { return true } else { return false } })
        XCTAssertEqual(seen.last, .ready)
        // A second install is a no-op (current manifest, sizes match).
        let t0 = Date()
        try await LiquidModelStore.install(from: base, to: dir)
        XCTAssertLessThan(Date().timeIntervalSince(t0), 5)
    }
}

final class LiquidRemoveTests: XCTestCase {
    private func tempRoot() throws -> URL {
        let root = FileManager.default.temporaryDirectory.appendingPathComponent("liquid-remove-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        return root
    }

    private func touch(_ url: URL) throws {
        try FileManager.default.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
        try Data("x".utf8).write(to: url)
    }

    /// The pack, a staged download and a retired tree all go; a neighbour that only shares a prefix stays.
    func testRemoveDeletesThePackAndWhatAnInstallLeftBeside() throws {
        let root = try tempRoot()
        defer { try? FileManager.default.removeItem(at: root) }
        let dir = root.appendingPathComponent("LiquidCodec", isDirectory: true)
        for file in LiquidModelStore.files { try touch(dir.appendingPathComponent(file)) }
        try touch(root.appendingPathComponent("LiquidCodec.partial-123/synth_head.f32.bin"))
        try touch(root.appendingPathComponent("LiquidCodec.old-ABC/pack.json"))
        try touch(root.appendingPathComponent("LiquidCodecOther/keep"))
        XCTAssertTrue(LiquidModelStore.isInstalled(at: dir))

        try LiquidModelStore.remove(at: dir)

        let left = try FileManager.default.contentsOfDirectory(atPath: root.path).sorted()
        XCTAssertEqual(left, ["LiquidCodecOther"])
        XCTAssertFalse(LiquidModelStore.isInstalled(at: dir))
        XCTAssertNoThrow(try LiquidModelStore.remove(at: dir), "nothing there is not an error")
    }

    /// The service deletes the pack and reports `.absent`.
    func testServiceRemoveGoesBackToAbsent() async throws {
        let root = try tempRoot()
        defer { try? FileManager.default.removeItem(at: root) }
        let dir = root.appendingPathComponent("LiquidCodec", isDirectory: true)
        for file in LiquidModelStore.files { try touch(dir.appendingPathComponent(file)) }
        let states = StateLog()
        let service = LiquidCodecService(
            base: URL(string: "https://invalid.example/")!, directory: dir, onReady: { _ in },
            onState: { states.append($0) })
        try await service.remove()
        XCTAssertFalse(FileManager.default.fileExists(atPath: dir.path))
        let state = await service.state
        XCTAssertEqual(state, .absent)
        XCTAssertEqual(states.all, [.absent])
    }

    /// Cancelling an install stops it before it fetches anything more.
    func testInstallStopsWhenCancelled() async throws {
        let root = try tempRoot()
        defer { try? FileManager.default.removeItem(at: root) }
        let dir = root.appendingPathComponent("LiquidCodec", isDirectory: true)
        let task = Task { try await LiquidModelStore.install(from: URL(string: "https://invalid.example/")!, to: dir) }
        task.cancel()
        do {
            try await task.value
            XCTFail("a cancelled install must not finish")
        } catch {}
        XCTAssertFalse(LiquidModelStore.isInstalled(at: dir))
    }
}

/// The guards that let the apps download the pack without asking: never cellular or Low Data Mode, never into a
/// nearly full volume, never into a backup.
final class LiquidDownloadGuardTests: XCTestCase {
    private func tempRoot() throws -> URL {
        let root = FileManager.default.temporaryDirectory.appendingPathComponent("liquid-guard-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        return root
    }

    /// A pack of the three model files, served from memory by `PackStub` through a session like the store's own.
    private func stubSession() -> URLSession {
        let configuration = URLSessionConfiguration.ephemeral
        configuration.protocolClasses = [PackStub.self]
        return URLSession(configuration: configuration)
    }

    func testFetchesNeverUseCellularOrLowDataMode() {
        let configuration = LiquidModelStore.session.configuration
        XCTAssertFalse(configuration.allowsExpensiveNetworkAccess)
        XCTAssertFalse(configuration.allowsConstrainedNetworkAccess)
    }

    func testRoomMeansTheReserveStaysFree() {
        let room = LiquidModelStore.hasRoom(available:needed:keeping:)
        XCTAssertTrue(room(3_000, 1_000, 2_000))
        XCTAssertFalse(room(2_999, 1_000, 2_000))
        XCTAssertTrue(room(nil, 1_000, 2_000), "unknown capacity does not stop a download")
    }

    /// The installed pack, and the staged tree before it, are excluded from backups.
    func testAnInstalledPackIsExcludedFromBackups() async throws {
        let root = try tempRoot()
        defer { try? FileManager.default.removeItem(at: root) }
        let dir = root.appendingPathComponent("LiquidCodec", isDirectory: true)
        // An earlier version's download that was cut off.
        let cutOff = root.appendingPathComponent("LiquidCodec.partial-0", isDirectory: true)
        try FileManager.default.createDirectory(at: cutOff, withIntermediateDirectories: true)
        try await LiquidModelStore.install(from: PackStub.base, to: dir, session: stubSession(), minimumFree: 0)
        XCTAssertTrue(LiquidModelStore.isInstalled(at: dir))
        XCTAssertEqual(try FileManager.default.contentsOfDirectory(atPath: root.path), ["LiquidCodec"])
        let values = try dir.resourceValues(forKeys: [.isExcludedFromBackupKey])
        XCTAssertEqual(values.isExcludedFromBackup, true)
    }

    /// Without room for the pack plus the reserve, nothing is fetched or staged.
    func testNoRoomFetchesNothing() async throws {
        let root = try tempRoot()
        defer { try? FileManager.default.removeItem(at: root) }
        let dir = root.appendingPathComponent("LiquidCodec", isDirectory: true)
        do {
            try await LiquidModelStore.install(from: PackStub.base, to: dir, session: stubSession(), minimumFree: .max / 2)
            XCTFail("an install without room must fail")
        } catch let failure as LiquidModelStore.Failure {
            XCTAssertTrue(failure.message.contains("free space"), failure.message)
        }
        XCTAssertEqual(try FileManager.default.contentsOfDirectory(atPath: root.path), [])
    }

    /// Room is judged by what iOS frees for something needed. The figure for data that is not essential kept a
    /// phone with 11 GB free from ever starting the download (2026-12-22).
    func testRoomIsWhatIOSMakesAvailable() throws {
        let here = FileManager.default.temporaryDirectory
        let important = try XCTUnwrap(
            here.resourceValues(forKeys: [.volumeAvailableCapacityForImportantUsageKey])
                .volumeAvailableCapacityForImportantUsage)
        try XCTSkipIf(important == 0, "this volume does not say")
        let available = try XCTUnwrap(LiquidModelStore.availableCapacity(near: here.appendingPathComponent("not/there")))
        XCTAssertEqual(Double(available), Double(important), accuracy: 1e9)
    }

    // MARK: - Downloads that go on while the app is suspended

    /// `LiquidPackFetch` on the stub's session: a background session takes no stub, but its delegate is the same.
    private func stubFetch(root: URL) -> LiquidPackFetch {
        LiquidPackFetch(root: root, configuration: stubSession().configuration)
    }

    func testTheBackgroundSessionKeepsTheRules() {
        let configuration = LiquidPackFetch.background(identifier: "liquid.test")
        XCTAssertFalse(configuration.allowsExpensiveNetworkAccess)
        XCTAssertFalse(configuration.allowsConstrainedNetworkAccess)
        XCTAssertFalse(configuration.isDiscretionary)
        XCTAssertTrue(configuration.sessionSendsLaunchEvents)
    }

    func testAPackInstallsThroughTheBackgroundFetch() async throws {
        let root = try tempRoot()
        defer { try? FileManager.default.removeItem(at: root) }
        let dir = root.appendingPathComponent("LiquidCodec", isDirectory: true)
        let progress = ProgressLog()
        try await LiquidModelStore.install(
            from: PackStub.base, to: dir, session: stubSession(), files: stubFetch(root: root), minimumFree: 0
        ) { progress.append($0) }
        XCTAssertTrue(LiquidModelStore.isInstalled(at: dir))
        XCTAssertNotNil(LiquidModelStore.installedManifest(at: dir))
        XCTAssertEqual(try FileManager.default.contentsOfDirectory(atPath: root.path), ["LiquidCodec"], "nothing left beside")
        XCTAssertEqual(progress.all.count, LiquidModelStore.files.count)
        XCTAssertEqual(try XCTUnwrap(progress.all.last), 1, accuracy: 1e-9)
    }

    /// A file the edge refuses fails the install and says why; what landed stays for the next attempt, which
    /// fetches only the rest, through the same session.
    func testAFailedFileSaysWhyAndTheNextAttemptGoesOn() async throws {
        let root = try tempRoot()
        defer { try? FileManager.default.removeItem(at: root) }
        defer { PackStub.refuse(nil) }
        let dir = root.appendingPathComponent("LiquidCodec", isDirectory: true)
        let fetch = stubFetch(root: root)
        let install = { [self] in
            try await LiquidModelStore.install(
                from: PackStub.base, to: dir, session: stubSession(), files: fetch, minimumFree: 0)
        }
        // The last one asked for, so the others have landed.
        let last = LiquidModelStore.files.sorted().last!
        PackStub.refuse(last)
        do {
            try await install()
            XCTFail("an install missing a file must fail")
        } catch {
            XCTAssertTrue(LiquidCodecService.describe(error).contains("HTTP 404"), "\(error)")
        }
        XCTAssertFalse(LiquidModelStore.isInstalled(at: dir))

        PackStub.refuse(nil)
        PackStub.forgetRequests()
        try await install()
        XCTAssertTrue(LiquidModelStore.isInstalled(at: dir))
        XCTAssertEqual(PackStub.requests, 2, "the manifest and the one file missing")
    }

    /// Turning the switch off mid-download stops it.
    func testACancelledBackgroundFetchStops() async throws {
        let root = try tempRoot()
        defer { try? FileManager.default.removeItem(at: root) }
        let dir = root.appendingPathComponent("LiquidCodec", isDirectory: true)
        let fetch = stubFetch(root: root)
        let session = stubSession()
        PackStub.stall(true)
        defer { PackStub.stall(false) }
        let task = Task {
            try await LiquidModelStore.install(from: PackStub.base, to: dir, session: session, files: fetch, minimumFree: 0)
        }
        try await Task.sleep(for: .milliseconds(200))
        task.cancel()
        do {
            try await task.value
            XCTFail("a cancelled install must not finish")
        } catch {}
        XCTAssertFalse(LiquidModelStore.isInstalled(at: dir))
    }

    // MARK: - Nothing downloads during a call

    /// Waits for `condition`, 10 s at most: a download that never moves again fails the test instead of hanging it.
    private func until(_ what: String, line: UInt = #line, _ condition: () -> Bool) async throws {
        let deadline = ContinuousClock.now + .seconds(10)
        while !condition() {
            guard ContinuousClock.now < deadline else {
                XCTFail("never: \(what)", line: line)
                throw LiquidModelStore.Failure(message: "never: \(what)")
            }
            try await Task.sleep(for: .milliseconds(5))
        }
    }

    /// An install under way, and how it ended once it has.
    private final class Install: @unchecked Sendable {
        let task: Task<Void, Error>
        private let lock = NSLock()
        private var ended: Result<Void, Error>?
        var result: Result<Void, Error>? { lock.withLock { ended } }

        init(_ dir: URL, _ session: URLSession, _ fetch: LiquidPackFetch) {
            task = Task {
                try await LiquidModelStore.install(
                    from: PackStub.base, to: dir, session: session, files: fetch, minimumFree: 0)
            }
            Task { [self] in
                let result = await task.result
                lock.withLock { ended = result }
            }
        }
    }

    private func every(_ fetch: LiquidPackFetch, is state: URLSessionTask.State) -> Bool {
        fetch.states == Array(repeating: state, count: LiquidModelStore.files.count)
    }

    /// A call is on already: only the manifest is asked for, and the files come once it is over.
    func testADownloadAskedForDuringACallWaitsForItsEnd() async throws {
        let root = try tempRoot()
        defer { try? FileManager.default.removeItem(at: root) }
        let dir = root.appendingPathComponent("LiquidCodec", isDirectory: true)
        let fetch = stubFetch(root: root)
        PackStub.forgetRequests()
        fetch.hold(true)
        let install = Install(dir, stubSession(), fetch)
        try await until("every file waits") { every(fetch, is: .suspended) }
        XCTAssertEqual(PackStub.requests, 1, "the manifest only")
        XCTAssertNil(install.result)
        fetch.hold(false)
        try await until("the install ends") { install.result != nil }
        try install.result?.get()
        XCTAssertTrue(LiquidModelStore.isInstalled(at: dir))
    }

    /// A call starts mid-download: it stops, and one release lets it go on however often the hold was said. (The
    /// system counts suspends: two need two resumes, and until then the task says it runs and never moves.)
    func testARunningDownloadPausesAndOneReleaseLetsItGoOn() async throws {
        let root = try tempRoot()
        defer { try? FileManager.default.removeItem(at: root) }
        let dir = root.appendingPathComponent("LiquidCodec", isDirectory: true)
        let fetch = stubFetch(root: root)
        PackStub.stall(true)
        defer { PackStub.stall(false) }
        let install = Install(dir, stubSession(), fetch)
        try await until("every file is asked for") {
            every(fetch, is: .running) && PackStub.stalledCount == LiquidModelStore.files.count
        }
        fetch.hold(true)
        fetch.hold(true)
        fetch.hold(true)
        try await until("every file pauses") { every(fetch, is: .suspended) }
        fetch.hold(false)
        try await until("every file goes on") { every(fetch, is: .running) }
        PackStub.answerStalled()
        try await until("the install ends") { install.result != nil }
        try install.result?.get()
        XCTAssertTrue(LiquidModelStore.isInstalled(at: dir))
    }

    /// Turned off during a call: the paused downloads end, and nothing waits for them.
    func testAPausedDownloadCanBeCancelled() async throws {
        let root = try tempRoot()
        defer { try? FileManager.default.removeItem(at: root) }
        let dir = root.appendingPathComponent("LiquidCodec", isDirectory: true)
        let fetch = stubFetch(root: root)
        fetch.hold(true)
        let install = Install(dir, stubSession(), fetch)
        try await until("every file waits") { every(fetch, is: .suspended) }
        install.task.cancel()
        try await until("the install ends") { install.result != nil }
        XCTAssertThrowsError(try install.result?.get()) { error in
            XCTAssertTrue(error is CancellationError || (error as? URLError)?.code == .cancelled, "\(error)")
        }
        try await until("no file is left waiting") { every(fetch, is: .completed) }
        XCTAssertFalse(LiquidModelStore.isInstalled(at: dir))
    }

    /// The app was ended during a call: the next launch finds the downloads paused, and running ones if it was ended
    /// otherwise. It goes on with those, not from the start.
    func testDownloadsAnEarlierLaunchLeftGoOn() async throws {
        for paused in [true, false] {
            let root = try tempRoot()
            defer { try? FileManager.default.removeItem(at: root) }
            let dir = root.appendingPathComponent("LiquidCodec", isDirectory: true)
            let fetch = stubFetch(root: root)
            PackStub.stall(true)
            defer { PackStub.stall(false) }
            PackStub.forgetRequests()
            let left = PackStub.files.map { name, url in
                let task = fetch.session().downloadTask(with: url)
                task.taskDescription = "LiquidCodec.partial-1/\(name)"
                task.resume()
                return task
            }
            try await until("the earlier launch asks") { PackStub.stalledCount == left.count }
            if paused { left.forEach { $0.suspend() } }

            let install = Install(dir, stubSession(), fetch)
            try await until("the install takes them up") { every(fetch, is: .running) }
            PackStub.answerStalled()
            try await until("the install ends") { install.result != nil }
            try install.result?.get()
            XCTAssertTrue(LiquidModelStore.isInstalled(at: dir))
            XCTAssertEqual(PackStub.requests, left.count + 1, "each file once, and the manifest (paused: \(paused))")
        }
    }

    /// The service's own downloads wait too: the first one, and the refresh of an installed pack.
    func testTheServiceHoldsItsDownloads() async throws {
        let root = try tempRoot()
        defer { try? FileManager.default.removeItem(at: root) }
        let dir = root.appendingPathComponent("LiquidCodec", isDirectory: true)
        let service = { [self] (fetch: LiquidPackFetch) in
            LiquidCodecService(
                base: PackStub.base, directory: dir, session: stubSession(), fetch: fetch, onReady: { _ in })
        }
        let first = stubFetch(root: root)
        let installs = service(first)
        XCTAssertFalse(installs.isHeld, "a launch starts with it off")
        installs.hold(true)
        XCTAssertTrue(installs.isHeld)
        PackStub.forgetRequests()
        await installs.prepare()
        try await until("the download waits") { every(first, is: .suspended) }
        XCTAssertEqual(PackStub.requests, 1, "the manifest only")
        installs.hold(false)
        try await until("the pack is in") { LiquidModelStore.isInstalled(at: dir) }

        // An older pack than the one served.
        let old = LiquidModelStore.Manifest(built: 0, files: try XCTUnwrap(LiquidModelStore.installedManifest(at: dir)).files)
        try JSONEncoder().encode(old).write(to: dir.appendingPathComponent("pack.json"))
        let second = stubFetch(root: root)
        let refreshes = service(second)
        refreshes.hold(true)
        await refreshes.prepare()
        try await until("the refresh waits") { every(second, is: .suspended) }
        XCTAssertEqual(LiquidModelStore.installedManifest(at: dir)?.built, 0)
        refreshes.hold(false)
        try await until("the new pack is in") { LiquidModelStore.installedManifest(at: dir)?.built == 1 }
    }

    func testAnAppWithoutItsOwnFetchKeepsTheRulesToo() {
        XCTAssertFalse(LiquidPackFetch.foreground.allowsExpensiveNetworkAccess)
        XCTAssertFalse(LiquidPackFetch.foreground.allowsConstrainedNetworkAccess)
    }

    /// Soon at first, then hourly for as long as it takes: nobody has to notice and tap anything.
    func testAFailedDownloadIsTriedAgainLessAndLessOften() {
        let delays = (1...6).map(LiquidCodecService.retryDelay(afterFailures:))
        XCTAssertEqual(delays, [60, 300, 900, 3_600, 3_600, 3_600].map { .seconds($0) })
    }

    func testTheReasonCarriesTheSystemsCode() {
        XCTAssertTrue(LiquidCodecService.describe(URLError(.notConnectedToInternet)).contains("NSURLErrorDomain -1009"))
        XCTAssertEqual(LiquidCodecService.describe(LiquidModelStore.Failure(message: "no room")), "no room")
    }
}

final class ProgressLog: @unchecked Sendable {
    private let lock = NSLock()
    private var values: [Double] = []
    func append(_ value: Double) { lock.withLock { values.append(value) } }
    var all: [Double] { lock.withLock { values } }
}

/// Serves a tiny pack: `pack.json` and each file by its SHA-256.
final class PackStub: URLProtocol {
    static let base = URL(string: "https://pack.stub/liquidcodec/")!
    private static let blobs: [String: Data] = Dictionary(
        uniqueKeysWithValues: LiquidModelStore.files.map { ($0, Data("stub \($0)".utf8)) })
    private static func sha(_ data: Data) -> String {
        SHA256.hash(data: data).map { String(format: "%02x", $0) }.joined()
    }
    private static var manifest: Data {
        let files = blobs.sorted { $0.key < $1.key }.map { name, data in
            LiquidModelStore.Manifest.File(path: name, size: data.count, sha256: sha(data))
        }
        return try! JSONEncoder().encode(LiquidModelStore.Manifest(built: 1, files: files))
    }

    private static let lock = NSLock()
    nonisolated(unsafe) private static var refused: String?
    nonisolated(unsafe) private static var stalled = false
    nonisolated(unsafe) private static var asked = 0
    /// Answer 404 for `name` (nil: for none).
    static func refuse(_ name: String?) { lock.withLock { refused = name } }
    nonisolated(unsafe) private static var waiting: [PackStub] = []
    /// Don't answer for a file, until `answerStalled` if ever.
    static func stall(_ on: Bool) { lock.withLock { stalled = on; waiting = [] } }
    static func answerStalled() {
        lock.withLock { defer { waiting = [] }; return waiting }.forEach { $0.answer($0.file) }
    }
    static var stalledCount: Int { lock.withLock { waiting.count } }
    /// Each file's name and where it is served.
    static var files: [(String, URL)] { blobs.map { ($0, base.appendingPathComponent("sha256/\(sha($1))")) } }
    static func forgetRequests() { lock.withLock { asked = 0 } }
    static var requests: Int { lock.withLock { asked } }

    override class func canInit(with request: URLRequest) -> Bool { request.url?.host == base.host }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }

    override func startLoading() {
        let url = request.url!
        let (refused, stalled) = Self.lock.withLock {
            Self.asked += 1
            return (Self.refused, Self.stalled)
        }
        if url.lastPathComponent == "pack.json" { return answer(Self.manifest) }
        if stalled { return Self.lock.withLock { Self.waiting.append(self) } }
        answer(refused.map { Self.blobs[$0] == file } == true ? nil : file)
    }

    /// The file asked for.
    private var file: Data? { Self.blobs.values.first { Self.sha($0) == request.url!.lastPathComponent } }

    private func answer(_ body: Data?) {
        let url = request.url!
        let response = HTTPURLResponse(url: url, statusCode: body == nil ? 404 : 200, httpVersion: nil, headerFields: nil)!
        client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
        client?.urlProtocol(self, didLoad: body ?? Data())
        client?.urlProtocolDidFinishLoading(self)
    }

    override func stopLoading() {}
}

final class StateLog: @unchecked Sendable {
    private let lock = NSLock()
    private var states: [LiquidCodecService.State] = []
    func append(_ s: LiquidCodecService.State) { lock.lock(); states.append(s); lock.unlock() }
    var all: [LiquidCodecService.State] { lock.lock(); defer { lock.unlock() }; return states }
}
