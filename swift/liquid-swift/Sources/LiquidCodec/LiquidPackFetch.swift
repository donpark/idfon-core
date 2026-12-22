import Foundation

/// Fetches pack files through a `URLSession` whose delegate it is, so the session can be a background one: iOS then
/// goes on downloading while the app is suspended, or after it was ended, and wakes the app when it is done. (The
/// async `URLSession` calls work only while the app runs: a download left with the app stopped at the ~30 s iOS
/// grants, 2026-12-22.)
///
/// All files are asked for at once, so a suspended app has nothing left to start. Each lands at its place under
/// `root` as it finishes, also when nobody waits for it (the app was relaunched for it): the next install finds it
/// there and verifies it.
public final class LiquidPackFetch: NSObject, URLSessionDownloadDelegate, @unchecked Sendable {
    struct Want: Sendable {
        let url: URL
        /// Where the file goes, relative to `root`; it names the task, also across launches (the app's container,
        /// and so `root`, may move between them).
        let path: String
    }

    private let root: URL
    private let configuration: URLSessionConfiguration
    private let lock = NSLock()
    private var opened: URLSession?
    /// The task each path is waited for from: a cancelled one of an earlier attempt may still report in.
    private var current: [String: Int] = [:]
    private var waiting: [String: CheckedContinuation<Void, Error>] = [:]
    private var finished: [String: Result<Void, Error>] = [:]
    /// A file that arrived but can't be used, told when its task completes.
    private var refused: [String: Error] = [:]
    private var eventsDone: (() -> Void)?

    /// - Parameters:
    ///   - root: the directory that holds the pack's directory.
    ///   - configuration: a background configuration, made with `background(identifier:)`.
    public init(root: URL, configuration: URLSessionConfiguration) {
        self.root = root
        self.configuration = configuration
    }

    /// A background session under the store's rules (never cellular or Low Data Mode: it waits for Wi-Fi). Not
    /// discretionary: a call waits for the pack.
    public static func background(identifier: String) -> URLSessionConfiguration {
        let configuration = URLSessionConfiguration.background(withIdentifier: identifier)
        configuration.sessionSendsLaunchEvents = true
        configuration.isDiscretionary = false
        LiquidModelStore.keepOffExpensiveNetworks(configuration)
        return configuration
    }

    /// iOS woke the app for this session (`handleEventsForBackgroundURLSession`): take the events in, then call
    /// `completion` on the main queue.
    public func woke(completion: @escaping () -> Void) {
        lock.withLock { eventsDone = completion }
        _ = session()
    }

    /// Fetch every one of `wants`, telling `arrived` as each lands. Downloads of theirs already running go on; any
    /// other of this session's stops. Cancelling the calling task stops them all.
    func fetch(_ wants: [Want], arrived: @Sendable (Want) throws -> Void) async throws {
        let session = session()
        let paths = Set(wants.map(\.path))
        var running: Set<String> = []
        for task in await session.allTasks {
            if task.state == .running, let path = task.taskDescription, paths.contains(path),
                running.insert(path).inserted
            {
                lock.withLock { current[path] = task.taskIdentifier }
                continue
            }
            task.cancel()
        }
        try Task.checkCancellation()
        for want in wants where !running.contains(want.path) {
            let task = session.downloadTask(with: want.url)
            task.taskDescription = want.path
            lock.withLock {
                current[want.path] = task.taskIdentifier
                finished[want.path] = nil
            }
            task.resume()
        }
        do {
            try await withTaskCancellationHandler {
                for want in wants {
                    try await wait(for: want.path)
                    try arrived(want)
                }
            } onCancel: {
                stop()
            }
        } catch {
            // One failed: the rest would land for nobody. The next attempt asks for them again.
            stop()
            throw error
        }
    }

    private func stop() {
        session().getAllTasks { tasks in tasks.forEach { $0.cancel() } }
    }

    private func wait(for path: String) async throws {
        try await withCheckedThrowingContinuation { continuation in
            let result = lock.withLock { () -> Result<Void, Error>? in
                if let result = finished.removeValue(forKey: path) { return result }
                waiting[path] = continuation
                return nil
            }
            if let result { continuation.resume(with: result) }
        }
    }

    private func session() -> URLSession {
        lock.withLock {
            if let opened { return opened }
            let session = URLSession(configuration: configuration, delegate: self, delegateQueue: nil)
            opened = session
            return session
        }
    }

    // MARK: - URLSessionDownloadDelegate

    public func urlSession(_ session: URLSession, downloadTask: URLSessionDownloadTask, didFinishDownloadingTo location: URL) {
        guard let path = downloadTask.taskDescription else { return }
        do {
            try LiquidModelStore.check(downloadTask.response, path)
            let fm = FileManager.default
            let dest = root.appendingPathComponent(path)
            try fm.createDirectory(at: dest.deletingLastPathComponent(), withIntermediateDirectories: true)
            try? fm.removeItem(at: dest)
            try fm.moveItem(at: location, to: dest)
        } catch {
            lock.withLock { refused[path] = error }
        }
    }

    public func urlSession(_ session: URLSession, task: URLSessionTask, didCompleteWithError error: Error?) {
        guard let path = task.taskDescription else { return }
        let (waiter, result) = lock.withLock { () -> (CheckedContinuation<Void, Error>?, Result<Void, Error>) in
            if let current = current[path], current != task.taskIdentifier { return (nil, .success(())) }
            let failure = refused.removeValue(forKey: path) ?? error
            let result: Result<Void, Error> = failure.map { .failure($0) } ?? .success(())
            let waiter = waiting.removeValue(forKey: path)
            if waiter == nil { finished[path] = result }
            return (waiter, result)
        }
        waiter?.resume(with: result)
    }

    public func urlSessionDidFinishEvents(forBackgroundURLSession session: URLSession) {
        guard let done = lock.withLock({ () -> (() -> Void)? in
            defer { eventsDone = nil }
            return eventsDone
        }) else { return }
        DispatchQueue.main.async(execute: done)
    }
}
