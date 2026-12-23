import Foundation

/// The codec's lifecycle in an app, shared by iOS and macOS: absent → downloading → loading → ready (or failed).
///
/// Policy: the codec is made ready as soon as the app wants it (the user turned it on, or an incoming call carries
/// it), not when a call starts; a call that finds it still on the way waits for it (`ready()`, no timeout). Only a
/// failure (download, verification, Core ML load) falls back. A download that failed is tried again by itself, less
/// and less often (`retryDelay`), until the pack is in. Once loaded, `onReady` hands the codec to the app,
/// which registers its callbacks with the media stack. `remove()` deletes the pack when the user turns it off.
/// `hold` keeps every download, a refresh too, off the network while a call is on.
public actor LiquidCodecService {
    public enum State: Sendable, Equatable {
        case absent
        case downloading(Double)
        case loading
        case ready
        case failed(String)
    }

    public private(set) var state: State
    private var codec: LiquidCallCodec?
    private var task: Task<LiquidCallCodec, Error>?
    /// The background refresh of an installed pack (a newer pack on the edge); `remove` stops it.
    private var refresh: Task<Void, Never>?
    /// A `remove` in flight; `prepare` and `ready` start only after it.
    private var removal: Task<Void, Error>?
    /// The next attempt at a download that failed, waiting its turn.
    private var retry: Task<Void, Never>?
    /// Downloads that failed in a row.
    private var failures = 0
    private let base: URL
    private let directory: URL
    private let session: URLSession
    private let fetch: LiquidPackFetch
    private let onReady: @Sendable (LiquidCallCodec) async -> Void
    private let onState: @Sendable (State) -> Void

    /// - Parameters:
    ///   - session: what asks for the pack's manifest.
    ///   - fetch: how the pack's files download, for one that goes on while the app is suspended (iOS); by default
    ///     only while the app runs.
    ///   - onReady: called once per successful load (register the callbacks here; keep `codec` alive).
    ///   - onState: every state change, for UI; may be called from any task.
    public init(
        base: URL = LiquidModelStore.defaultPackURL, directory: URL = LiquidModelStore.defaultDirectory,
        session: URLSession = LiquidModelStore.session, fetch: LiquidPackFetch? = nil,
        onReady: @escaping @Sendable (LiquidCallCodec) async -> Void,
        onState: @escaping @Sendable (State) -> Void = { _ in }
    ) {
        self.base = base
        self.directory = directory
        self.session = session
        self.fetch = fetch
            ?? LiquidPackFetch(root: directory.deletingLastPathComponent(), configuration: LiquidPackFetch.foreground)
        self.onReady = onReady
        self.onState = onState
        self.state = .absent
    }

    /// Start making the codec ready (download if needed, then load) without waiting. Idempotent; a failed attempt
    /// is retried by the next call.
    public func prepare() {
        if let removal {
            Task { _ = await removal.result; self.prepare() }
            return
        }
        _ = start()
    }

    /// Wait until the codec is ready, starting the work if nobody has. Throws only on a real failure.
    @discardableResult
    public func ready() async throws -> LiquidCallCodec {
        if let removal { _ = await removal.result }
        return try await start().value
    }

    public var isReady: Bool { codec != nil }

    /// Whether downloads wait (`LiquidPackFetch.hold`): on for as long as any call is on.
    public nonisolated func hold(_ on: Bool) { fetch.hold(on) }
    public nonisolated var isHeld: Bool { fetch.isHeld }

    private func start() -> Task<LiquidCallCodec, Error> {
        if let task { return task }
        retry?.cancel()
        retry = nil
        let base = base, directory = directory, session = session, fetch = fetch
        let task = Task<LiquidCallCodec, Error> {
            do {
                if !LiquidModelStore.isInstalled(at: directory) {
                    set(.downloading(0))
                    try await LiquidModelStore.install(from: base, to: directory, session: session, files: fetch) { fraction in
                        Task { await self.set(.downloading(fraction)) }
                    }
                    failures = 0
                } else {
                    // Installed: load first (calls must not wait on the network), then refresh in the background.
                    startRefresh()
                }
                set(.loading)
                let loaded = try await Task.detached(priority: .userInitiated) {
                    try LiquidCallCodec.load(from: directory)
                }.value
                try Task.checkCancellation()  // removed while loading: do not hand it to the app
                codec = loaded
                await onReady(loaded)
                set(.ready)
                return loaded
            } catch {
                // A cancel comes only from `remove`, which reports `.absent` itself.
                if !Task.isCancelled {
                    set(.failed(Self.describe(error)))
                    if !LiquidModelStore.isInstalled(at: directory) { scheduleRetry() }
                }
                self.task = nil  // let the next prepare/ready retry
                throw error
            }
        }
        self.task = task
        return task
    }

    /// How long after `failures` failed downloads in a row the next one starts: soon at first (a network that was
    /// just joined), then once an hour (no room, the edge down). Each costs one small request.
    public static func retryDelay(afterFailures failures: Int) -> Duration {
        switch failures {
        case ...1: return .seconds(60)
        case 2: return .seconds(5 * 60)
        case 3: return .seconds(15 * 60)
        default: return .seconds(60 * 60)
        }
    }

    private func scheduleRetry() {
        failures += 1
        let delay = Self.retryDelay(afterFailures: failures)
        retry = Task {
            try? await Task.sleep(for: delay)
            guard !Task.isCancelled else { return }
            self.prepare()
        }
    }

    /// Why it failed, for the log: what the system says, and its code, which survives translation.
    static func describe(_ error: Error) -> String {
        if let failure = error as? LiquidModelStore.Failure { return failure.message }
        let ns = error as NSError
        return "\(error.localizedDescription) (\(ns.domain) \(ns.code))"
    }

    private func startRefresh() {
        // One at a time: a second would wait for the same files (a load that failed and is tried again).
        guard refresh == nil else { return }
        let base = base, directory = directory, session = session, fetch = fetch
        refresh = Task.detached(priority: .background) {
            try? await LiquidModelStore.install(from: base, to: directory, session: session, files: fetch)
            await self.refreshed()
        }
    }

    private func refreshed() {
        if removal == nil { refresh = nil }
    }

    /// Stop any download or refresh, delete the pack (and anything staged), and go back to `.absent`. The next
    /// `prepare` or `ready` downloads it again. A codec already loaded stays in memory with whoever holds it: the
    /// app keeps its registration until it quits, and does not register a second one.
    public func remove() async throws {
        if let removal { return try await removal.value }
        let task = task, refresh = refresh, directory = directory
        task?.cancel()
        refresh?.cancel()
        retry?.cancel()
        retry = nil
        failures = 0
        self.task = nil
        self.refresh = nil
        codec = nil
        let removal = Task<Void, Error> {
            // Wait for both to stop so neither writes into the directory after it is gone.
            _ = try? await task?.value
            await refresh?.value
            try LiquidModelStore.remove(at: directory)
        }
        self.removal = removal
        let result = await removal.result
        self.removal = nil
        state = .absent
        onState(.absent)
        try result.get()
    }

    private func set(_ new: State) {
        // Progress reports land out of order across tasks; never move backwards within a download.
        if case .downloading(let old) = state, case .downloading(let next) = new, next < old { return }
        if state == .ready, case .downloading = new { return }
        state = new
        onState(new)
    }
}
