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

    /// The C callback set, driven the way crates/iroh-c-ffi/src/liquid.rs drives it. Needs the models:
    /// LIQUID_MODELS=<dir with the .mlmodelc files> swift test
    func testCallbacksRoundTripAndRecover() throws {
        guard let dir = ProcessInfo.processInfo.environment["LIQUID_MODELS"] else {
            throw XCTSkip("set LIQUID_MODELS to the models directory")
        }
        let codec = try LiquidCallCodec.load(from: URL(fileURLWithPath: dir))
        let cb = codec.callbacks
        XCTAssertEqual(cb.bitrate, 3400)
        let enc = try XCTUnwrap(cb.encoderNew(cb.context))
        let dec = try XCTUnwrap(cb.decoderNew(cb.context))
        defer {
            cb.encoderFree(enc)
            cb.decoderFree(dec)
        }
        var packets: [[UInt8]] = []
        for k in 0..<10 {
            let pcm = (0..<1920).map { n in Float(sin(Double(k * 1920 + n) * 2 * .pi * 220 / 24000) * 0.3) }
            var out = [UInt8](repeating: 0, count: 256)
            let n = pcm.withUnsafeBufferPointer { p in
                out.withUnsafeMutableBufferPointer { cb.encode(enc, p.baseAddress, 1920, $0.baseAddress, 256) }
            }
            XCTAssertEqual(n, 34)
            packets.append(Array(out.prefix(Int(n))))
        }
        var energy: Float = 0
        for (k, packet) in packets.enumerated() {
            var pcm = [Float](repeating: 0, count: 1920)
            let n: Int32
            if k == 5 {  // lost: rebuilt from packet 6's redundant copy
                n = packets[6].withUnsafeBufferPointer { p in
                    pcm.withUnsafeMutableBufferPointer { cb.recover(dec, p.baseAddress, p.count, 1, $0.baseAddress, 1920) }
                }
            } else {
                n = packet.withUnsafeBufferPointer { p in
                    pcm.withUnsafeMutableBufferPointer { cb.decode(dec, p.baseAddress, p.count, $0.baseAddress, 1920) }
                }
            }
            XCTAssertEqual(n, 1920)
            if k >= 3 { energy += pcm.reduce(0) { $0 + $1 * $1 } }
        }
        XCTAssertGreaterThan(energy, 10, "a 220 Hz tone should decode to audible output")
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
        XCTAssertEqual(codec.bitrate, 3400)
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
        try await LiquidModelStore.install(from: PackStub.base, to: dir, session: stubSession(), minimumFree: 0)
        XCTAssertTrue(LiquidModelStore.isInstalled(at: dir))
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

    override class func canInit(with request: URLRequest) -> Bool { request.url?.host == base.host }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }

    override func startLoading() {
        let url = request.url!
        let body: Data?
        if url.lastPathComponent == "pack.json" {
            body = Self.manifest
        } else {
            body = Self.blobs.values.first { Self.sha($0) == url.lastPathComponent }
        }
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
