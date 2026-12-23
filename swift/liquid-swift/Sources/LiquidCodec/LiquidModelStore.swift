import CryptoKit
import Foundation
import os

/// Where the models live, whether they are complete, and how they get there: the content-addressed pack on the
/// idfon edge (`<base>/pack.json` plus `<base>/sha256/<hash>`, the PhononPack format). One place for the file list, so install and load agree.
public enum LiquidModelStore {
    /// The models `LiquidModels` loads; everything else in the pack (license, notice) is installed alongside.
    public static let files = ["LiquidEncoder-W8.mlmodelc", "LiquidDecoder-C24.mlmodelc", "synth_head.f32.bin"]

    /// The BunnyCDN-fronted pack (`https://idfon.net/models/liquidcodec/` is the origin).
    public static let defaultPackURL = URL(string: "https://files.idfon.net/models/liquidcodec/")!

    /// Application Support/LiquidCodec: inside the app's container on iOS, so deleting the app deletes it. An app
    /// whose Application Support is shared (the unsandboxed mac app) passes its own directory instead.
    public static var defaultDirectory: URL {
        FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
            .appendingPathComponent("LiquidCodec", isDirectory: true)
    }

    /// The session every fetch uses: never over an expensive network (cellular, a hotspot) or a constrained one (Low
    /// Data Mode). A download that starts on Wi-Fi fails when Wi-Fi drops instead of going on over cellular, and a
    /// refresh never spends cellular data. The apps download the pack without asking (idfon-home
    /// docs/liquidcodec.md, 2026-12-19), so this is enforced here, not only by their path check before they start.
    public static let session: URLSession = {
        let configuration = URLSessionConfiguration.default
        keepOffExpensiveNetworks(configuration)
        return URLSession(configuration: configuration)
    }()

    static func keepOffExpensiveNetworks(_ configuration: URLSessionConfiguration) {
        configuration.allowsExpensiveNetworkAccess = false
        configuration.allowsConstrainedNetworkAccess = false
    }

    /// What must stay free after a download, in bytes: the pack is never worth filling a device, so an install
    /// without room for the pack plus this much fails, and the app tries again later. 2 GB, the level below which
    /// the iOS app already reclaims its other model store.
    public static let minimumFreeAfter: Int64 = 2_000_000_000

    public static func isInstalled(at directory: URL = defaultDirectory) -> Bool {
        files.allSatisfy { FileManager.default.fileExists(atPath: directory.appendingPathComponent($0).path) }
    }

    public struct Manifest: Codable, Sendable {
        public struct File: Codable, Sendable {
            public let path: String
            public let size: Int
            public let sha256: String
        }
        public let built: Int64
        public let files: [File]
        public var totalBytes: Int { files.reduce(0) { $0 + $1.size } }

        /// Most files and bytes a pack may list: several times what one holds.
        static let maximumFiles = 1000
        static let maximumBytes = 4_000_000_000

        /// Refuse a manifest that could write outside the pack's own directory, or trap here. `pack.json` comes over
        /// the network unsigned, and each `path` names a file to write: on the mac app, which has no sandbox,
        /// `../../LaunchAgents/x.plist` would be a program that starts at login (security review 2026-11-26, M10).
        func check() throws {
            var seen = Set<String>()
            var total = 0
            guard files.count <= Self.maximumFiles else { throw Failure(message: "pack.json lists too many files") }
            for file in files {
                // One path, spelled one way: the volume may not tell upper from lower case.
                guard Self.isPlain(file.path), seen.insert(file.path.lowercased()).inserted else {
                    throw Failure(message: "pack.json has a bad file name")
                }
                guard file.sha256.utf8.count == 64, file.sha256.allSatisfy(\.isHexDigit),
                      file.size >= 0, file.size <= Self.maximumBytes - total
                else { throw Failure(message: "pack.json has a bad size or hash") }
                total += file.size
            }
        }

        /// A relative path of ordinary names, and not the manifest's own.
        static func isPlain(_ path: String) -> Bool {
            guard path.utf8.count <= 512, path.lowercased() != "pack.json" else { return false }
            return path.split(separator: "/", omittingEmptySubsequences: false).allSatisfy { name in
                !name.isEmpty && name != "." && name != ".."
                    && name.unicodeScalars.allSatisfy { $0.isASCII && $0.value > 0x20 && $0 != "\\" && $0 != ":" }
            }
        }
    }

    public struct Failure: LocalizedError {
        public let message: String
        public var errorDescription: String? { message }
    }

    /// Install (or update) the pack `base` serves at `directory`. Already current → returns at once. Otherwise each
    /// file is fetched by hash, its size and SHA-256 verified, and the finished tree swapped in whole, so a crash or
    /// a failed fetch never leaves a half pack where `LiquidModels` would load it. Offline with a complete install
    /// is not an error. `progress` gets the fraction of bytes in hand (0...1). Cancelling the calling task stops it
    /// between files or mid-fetch; what it fetched stays staged for the next attempt, or for `remove`.
    ///
    /// With `files`, the pack's files (not the manifest) are fetched through it instead of `session`, which keeps
    /// going while the app is suspended.
    ///
    /// Fetches go through `session` (never cellular or Low Data Mode). A pack that would leave less than
    /// `minimumFree` bytes free on the volume is not fetched (`Failure`). The staged tree, and so the installed
    /// one, is excluded from backups: the pack downloads again on any device.
    public static func install(
        from base: URL = defaultPackURL, to directory: URL = defaultDirectory,
        session: URLSession = LiquidModelStore.session, files fetch: LiquidPackFetch? = nil,
        minimumFree: Int64 = minimumFreeAfter,
        progress: @Sendable (Double) -> Void = { _ in }
    ) async throws {
        let fm = FileManager.default
        let want: Manifest
        do {
            let (data, response) = try await session.data(from: base.appendingPathComponent("pack.json"))
            try check(response, "pack.json")
            want = try JSONDecoder().decode(Manifest.self, from: data)
            try want.check()
        } catch {
            if isInstalled(at: directory) { return }
            throw error
        }
        if installedManifest(at: directory)?.built == want.built, sizesMatch(want, at: directory) {
            progress(1)
            return
        }

        let needed = Int64(want.totalBytes)
        let available = availableCapacity(near: directory)
        guard hasRoom(available: available, needed: needed, keeping: minimumFree) else {
            throw Failure(
                message: "not enough free space for the \(needed / 1_000_000) MB pack: "
                    + "\((available ?? 0) / 1_000_000) MB free, \(minimumFree / 1_000_000) MB must stay free")
        }

        let staging = directory.deletingLastPathComponent()
            .appendingPathComponent("\(directory.lastPathComponent).partial-\(want.built)", isDirectory: true)
        try fm.createDirectory(at: staging, withIntermediateDirectories: true)
        excludeFromBackup(staging)
        if let fetch {
            // A staged file from an interrupted attempt, or one that landed while nobody waited, counts when it
            // verifies.
            let missing = try want.files.filter { !(try matches(staging.appendingPathComponent($0.path), $0)) }
            let byPath = Dictionary(uniqueKeysWithValues: missing.map { ("\(staging.lastPathComponent)/\($0.path)", $0) })
            let sizes = OSAllocatedUnfairLock(initialState: want.totalBytes - missing.reduce(0) { $0 + $1.size })
            try await fetch.fetch(missing.map {
                .init(
                    url: base.appendingPathComponent("sha256/\($0.sha256)"),
                    path: "\(staging.lastPathComponent)/\($0.path)")
            }) { landed in
                guard let file = byPath[landed.path] else { return }
                try verify(staging.appendingPathComponent(file.path), file)
                let done = sizes.withLock { done in
                    done += file.size
                    return done
                }
                progress(Double(done) / Double(max(want.totalBytes, 1)))
            }
        }
        var done = 0
        for file in want.files where fetch == nil {
            try Task.checkCancellation()
            let dest = staging.appendingPathComponent(file.path)
            // A staged file from an interrupted attempt counts when it verifies.
            if !(try matches(dest, file)) {
                let (tmp, response) = try await session.download(
                    from: base.appendingPathComponent("sha256/\(file.sha256)"))
                try check(response, file.path)
                try fm.createDirectory(at: dest.deletingLastPathComponent(), withIntermediateDirectories: true)
                try? fm.removeItem(at: dest)
                try fm.moveItem(at: tmp, to: dest)
                try verify(dest, file)
            }
            done += file.size
            progress(Double(done) / Double(max(want.totalBytes, 1)))
        }
        try Task.checkCancellation()
        try JSONEncoder().encode(want).write(to: staging.appendingPathComponent("pack.json"))

        // Swap: the old tree (if any) moves aside first, so `directory` is always either complete or absent.
        let retired = directory.deletingLastPathComponent()
            .appendingPathComponent("\(directory.lastPathComponent).old-\(UUID().uuidString)", isDirectory: true)
        if fm.fileExists(atPath: directory.path) { try fm.moveItem(at: directory, to: retired) }
        try fm.moveItem(at: staging, to: directory)
        excludeFromBackup(directory)
        // `retired`, and what an interrupted download of an earlier version or an earlier swap left behind.
        try? removeLeftovers(beside: directory)
    }

    /// Whether `needed` more bytes leave at least `reserve` free. An unknown capacity does not stop a download.
    public static func hasRoom(available: Int64?, needed: Int64, keeping reserve: Int64) -> Bool {
        guard let available else { return true }
        return available - needed >= reserve
    }

    /// Free space on the volume that holds `url`, asked of its nearest existing ancestor (Application Support may
    /// not exist yet): what iOS makes available for something the person needs, its caches cleared. The figure for
    /// data that is not essential (`…ForOpportunisticUsage`) kept every download from starting on a phone with
    /// 11 GB free by this one, and calls stayed on Opus (2026-12-22).
    static func availableCapacity(near url: URL) -> Int64? {
        var probe = url
        while !FileManager.default.fileExists(atPath: probe.path) {
            let parent = probe.deletingLastPathComponent()
            if parent.path == probe.path { return nil }
            probe = parent
        }
        let values = try? probe.resourceValues(
            forKeys: [.volumeAvailableCapacityForImportantUsageKey, .volumeAvailableCapacityKey])
        // Some volumes answer 0 for it: then what is free as it stands.
        if let available = values?.volumeAvailableCapacityForImportantUsage, available > 0 { return available }
        return values?.volumeAvailableCapacity.map(Int64.init)
    }

    /// Out of iCloud and computer backups (iOS) and Time Machine (mac). The flag moves with the directory, so the
    /// staged tree's carries over to the installed one; it is set again after the swap all the same.
    static func excludeFromBackup(_ url: URL) {
        var url = url
        var values = URLResourceValues()
        values.isExcludedFromBackup = true
        try? url.setResourceValues(values)
    }

    /// Delete the pack at `directory` and what an install leaves beside it (a staged `.partial-*` tree from an
    /// interrupted download, a retired `.old-*` tree). Nothing there is not an error. Call it only when no install
    /// is running into `directory` (`LiquidCodecService.remove` stops its own first).
    public static func remove(at directory: URL = defaultDirectory) throws {
        try removeLeftovers(beside: directory)
        let fm = FileManager.default
        if fm.fileExists(atPath: directory.path) { try fm.removeItem(at: directory) }
    }

    private static func removeLeftovers(beside directory: URL) throws {
        let fm = FileManager.default
        let parent = directory.deletingLastPathComponent()
        let name = directory.lastPathComponent
        let siblings = (try? fm.contentsOfDirectory(atPath: parent.path)) ?? []
        for sibling in siblings where sibling.hasPrefix("\(name).partial-") || sibling.hasPrefix("\(name).old-") {
            try fm.removeItem(at: parent.appendingPathComponent(sibling, isDirectory: true))
        }
    }

    public static func installedManifest(at directory: URL = defaultDirectory) -> Manifest? {
        guard let data = try? Data(contentsOf: directory.appendingPathComponent("pack.json")) else { return nil }
        return try? JSONDecoder().decode(Manifest.self, from: data)
    }

    /// The id a call names the loaded model by (`media_liquid_set_model`): a hash of the path and SHA-256 of every
    /// pack file `LiquidModels` loads (`files`, and the files inside those directories), sorted. Two devices compute
    /// the same id for the same models whatever else the pack holds (license, notice, its `built` time), and
    /// another id for any other model. nil when the manifest lists none of them.
    public static func modelID(of manifest: Manifest) -> String? {
        let lines = manifest.files
            .filter { file in files.contains { file.path == $0 || file.path.hasPrefix($0 + "/") } }
            .map { "\($0.path) \($0.sha256.lowercased())" }
            .sorted()
        guard !lines.isEmpty else { return nil }
        let digest = SHA256.hash(data: Data(lines.joined(separator: "\n").utf8))
        return "sha256-" + digest.prefix(8).map { String(format: "%02x", $0) }.joined()
    }

    private static func sizesMatch(_ manifest: Manifest, at directory: URL) -> Bool {
        manifest.files.allSatisfy { file in
            let attrs = try? FileManager.default.attributesOfItem(atPath: directory.appendingPathComponent(file.path).path)
            return (attrs?[.size] as? Int) == file.size
        }
    }

    private static func matches(_ url: URL, _ file: Manifest.File) throws -> Bool {
        guard let attrs = try? FileManager.default.attributesOfItem(atPath: url.path),
              (attrs[.size] as? Int) == file.size
        else { return false }
        let handle = try FileHandle(forReadingFrom: url)
        defer { try? handle.close() }
        var hasher = SHA256()
        while let chunk = try handle.read(upToCount: 1 << 20), !chunk.isEmpty { hasher.update(data: chunk) }
        return hasher.finalize().map { String(format: "%02x", $0) }.joined() == file.sha256
    }

    /// Refuse, and delete, a fetched file that is not `file`.
    private static func verify(_ url: URL, _ file: Manifest.File) throws {
        guard try matches(url, file) else {
            try? FileManager.default.removeItem(at: url)
            throw Failure(message: "\(file.path): size or SHA-256 mismatch")
        }
    }

    static func check(_ response: URLResponse?, _ what: String) throws {
        guard let http = response as? HTTPURLResponse, (200..<300).contains(http.statusCode) else {
            let code = (response as? HTTPURLResponse)?.statusCode ?? -1
            throw Failure(message: "\(what): HTTP \(code)")
        }
    }
}
