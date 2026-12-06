import Foundation

/// The codec's lifecycle in an app, shared by iOS and macOS: absent → downloading → loading → ready (or failed).
///
/// Policy: the codec is made ready as soon as the app wants it (the user turned it on, or an incoming call carries
/// it), not when a call starts; a call that finds it still on the way waits for it (`ready()`, no timeout). Only a
/// failure (download, verification, Core ML load) falls back. Once loaded, `onReady` hands the codec to the app,
/// which registers its callbacks with the media stack. `remove()` deletes the pack when the user turns it off.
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
    private let base: URL
    private let directory: URL
    private let onReady: @Sendable (LiquidCallCodec) async -> Void
    private let onState: @Sendable (State) -> Void

    /// - Parameters:
    ///   - onReady: called once per successful load (register the callbacks here; keep `codec` alive).
    ///   - onState: every state change, for UI; may be called from any task.
    public init(
        base: URL = LiquidModelStore.defaultPackURL, directory: URL = LiquidModelStore.defaultDirectory,
        onReady: @escaping @Sendable (LiquidCallCodec) async -> Void,
        onState: @escaping @Sendable (State) -> Void = { _ in }
    ) {
        self.base = base
        self.directory = directory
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

    private func start() -> Task<LiquidCallCodec, Error> {
        if let task { return task }
        let base = base, directory = directory
        let task = Task<LiquidCallCodec, Error> {
            do {
                if !LiquidModelStore.isInstalled(at: directory) {
                    set(.downloading(0))
                    try await LiquidModelStore.install(from: base, to: directory) { fraction in
                        Task { await self.set(.downloading(fraction)) }
                    }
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
                if !Task.isCancelled { set(.failed(error.localizedDescription)) }
                self.task = nil  // let the next prepare/ready retry
                throw error
            }
        }
        self.task = task
        return task
    }

    private func startRefresh() {
        let base = base, directory = directory
        refresh = Task.detached(priority: .background) { try? await LiquidModelStore.install(from: base, to: directory) }
    }

    /// Stop any download or refresh, delete the pack (and anything staged), and go back to `.absent`. The next
    /// `prepare` or `ready` downloads it again. A codec already loaded stays in memory with whoever holds it: the
    /// app keeps its registration until it quits, and does not register a second one.
    public func remove() async throws {
        if let removal { return try await removal.value }
        let task = task, refresh = refresh, directory = directory
        task?.cancel()
        refresh?.cancel()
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
