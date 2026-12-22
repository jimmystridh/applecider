// JSON-RPC 2.0 client over the agent's unix socket (design §8): requests get
// matched responses; server notifications surface as an AsyncStream of events.

import Foundation
import Network

public enum AgentClientError: Error, CustomStringConvertible {
    case notConnected
    case connectionClosed
    case rpc(code: Int, message: String)
    case badResponse(String)

    public var description: String {
        switch self {
        case .notConnected: return "not connected to the agent"
        case .connectionClosed: return "the agent closed the connection"
        case .rpc(let code, let message): return "agent error \(code): \(message)"
        case .badResponse(let detail): return "bad response: \(detail)"
        }
    }
}

public actor AgentClient {
    public static func defaultSocketPath() -> String {
        if let env = ProcessInfo.processInfo.environment["CIDER_SOCKET"] {
            return env
        }
        let home = FileManager.default.homeDirectoryForCurrentUser.path
        return home + "/Library/Application Support/AppleCider/agent.sock"
    }

    private var connection: NWConnection?
    private var buffer = Data()
    /// Bytes of `buffer` already known to hold no newline.
    private var scannedBytes = 0
    private var nextID: UInt64 = 1
    private var pending: [UInt64: CheckedContinuation<Data, Error>] = [:]
    private var eventContinuations: [UUID: AsyncStream<[AgentEvent]>.Continuation] = [:]
    private var subscribed = false
    private var pendingEvents: [AgentEvent] = []
    private var flushScheduled = false

    /// How often batched events are delivered to subscribers.
    private static let flushInterval: UInt64 = 100_000_000 // 100 ms

    public init() {}

    public func connect(path: String = AgentClient.defaultSocketPath()) async throws {
        reset(failingWith: AgentClientError.connectionClosed)
        let connection = NWConnection(to: .unix(path: path), using: .tcp)
        self.connection = connection

        try await withCheckedThrowingContinuation { (cont: CheckedContinuation<Void, Error>) in
            let once = OnceFlag()
            connection.stateUpdateHandler = { state in
                switch state {
                case .ready:
                    if once.tryClaim() {
                        cont.resume()
                    }
                case .failed(let error):
                    if once.tryClaim() {
                        cont.resume(throwing: error)
                    }
                case .waiting(let error):
                    // A local unix socket is either there or it isn't —
                    // NWConnection's retry loop would wait forever on a
                    // missing socket file. Fail fast instead.
                    if once.tryClaim() {
                        connection.cancel()
                        cont.resume(throwing: error)
                    }
                default:
                    break
                }
            }
            connection.start(queue: .global(qos: .userInitiated))
        }
        receiveLoop()
    }

    public func disconnect() {
        reset(failingWith: AgentClientError.connectionClosed)
    }

    /// Drop everything tied to the current connection, so a later `connect`
    /// starts clean and subscribes to events again.
    private func reset(failingWith error: Error) {
        connection?.cancel()
        connection = nil
        subscribed = false
        buffer.removeAll()
        scannedBytes = 0
        pendingEvents.removeAll()
        failAllPending(with: error)
        for continuation in eventContinuations.values {
            continuation.finish()
        }
        eventContinuations.removeAll()
    }

    // -- requests -------------------------------------------------------------

    public func request<T: Decodable>(_ method: String) async throws -> T {
        try await request(method, params: EmptyParams())
    }

    public func request<P: Encodable, T: Decodable>(_ method: String, params: P) async throws -> T {
        guard let connection else { throw AgentClientError.notConnected }
        let id = nextID
        nextID += 1

        let envelope = RequestEnvelope(jsonrpc: "2.0", id: id, method: method, params: params)
        var data = try JSONEncoder().encode(envelope)
        data.append(0x0A)

        let response: Data = try await withCheckedThrowingContinuation { cont in
            pending[id] = cont
            connection.send(
                content: data,
                completion: .contentProcessed { [weak self] error in
                    guard let error else { return }
                    Task { await self?.fail(id: id, with: error) }
                })
        }
        if T.self == VoidResult.self {
            return VoidResult() as! T
        }
        return try JSONDecoder().decode(ResponseEnvelope<T>.self, from: response).result
    }

    /// Subscribe (once) and stream events for the life of the connection.
    ///
    /// Events arrive in coalesced batches (≤ 10 batches/s): a compression job
    /// can emit hundreds of per-file events per second, and delivering each
    /// one as its own main-actor hop backs the UI up by hours on big sweeps.
    public func events() async throws -> AsyncStream<[AgentEvent]> {
        if !subscribed {
            let _: Bool = try await request("events.subscribe")
            subscribed = true
        }
        let id = UUID()
        return AsyncStream { continuation in
            self.eventContinuations[id] = continuation
            continuation.onTermination = { _ in
                Task { await self.removeEventContinuation(id) }
            }
        }
    }

    private func enqueueEvent(_ event: AgentEvent) {
        pendingEvents.append(event)
        if !flushScheduled {
            flushScheduled = true
            Task { [weak self] in
                try? await Task.sleep(nanoseconds: AgentClient.flushInterval)
                await self?.flushEvents()
            }
        }
    }

    private func flushEvents() {
        flushScheduled = false
        guard !pendingEvents.isEmpty else { return }
        let batch = Self.coalesce(pendingEvents)
        pendingEvents.removeAll(keepingCapacity: true)
        for continuation in eventContinuations.values {
            continuation.yield(batch)
        }
    }

    /// Collapse high-frequency per-file noise inside one batch: keep only the
    /// latest progress per file, and drop started/progress/done triplets whose
    /// whole lifetime fell inside this batch — the UI could never have shown
    /// them anyway. Job/scan/volume events always survive.
    static func coalesce(_ events: [AgentEvent]) -> [AgentEvent] {
        guard events.count > 8 else { return events }
        var lastProgress: [String: Int] = [:]
        var startedAt: [String: Int] = [:]
        var dropped = Set<Int>()
        for (index, event) in events.enumerated() {
            switch event {
            case .fileStarted(_, let path, _):
                startedAt[path] = index
            case .fileProgress(_, let path, _, _):
                if let previous = lastProgress[path] {
                    dropped.insert(previous)
                }
                lastProgress[path] = index
            case .fileDone(_, let path), .fileSkipped(_, let path, _):
                if let started = startedAt.removeValue(forKey: path) {
                    dropped.insert(started)
                    dropped.insert(index)
                    if let progress = lastProgress.removeValue(forKey: path) {
                        dropped.insert(progress)
                    }
                }
            default:
                break
            }
        }
        guard !dropped.isEmpty else { return events }
        return events.enumerated()
            .filter { !dropped.contains($0.offset) }
            .map(\.element)
    }

    private func removeEventContinuation(_ id: UUID) {
        eventContinuations.removeValue(forKey: id)
    }

    // -- receive path -----------------------------------------------------------

    private func receiveLoop() {
        guard let connection else { return }
        connection.receive(minimumIncompleteLength: 1, maximumLength: 1 << 18) {
            [weak self] data, _, isComplete, error in
            Task {
                await self?.handleReceive(
                    from: connection, data: data, isComplete: isComplete, error: error)
            }
        }
    }

    private func handleReceive(
        from source: NWConnection, data: Data?, isComplete: Bool, error: NWError?
    ) {
        guard source === connection else { return } // superseded by a reconnect
        if let data, !data.isEmpty {
            buffer.append(data)
            drainLines()
        }
        if error != nil || isComplete {
            flushEvents()
            reset(failingWith: AgentClientError.connectionClosed)
            return
        }
        receiveLoop()
    }

    private func drainLines() {
        var lineStart = buffer.startIndex
        var searchStart = buffer.startIndex + scannedBytes
        while let newline = buffer[searchStart...].firstIndex(of: 0x0A) {
            if newline > lineStart {
                route(line: buffer.subdata(in: lineStart..<newline))
            }
            lineStart = newline + 1
            searchStart = lineStart
        }
        buffer = lineStart == buffer.startIndex ? buffer : Data(buffer[lineStart...])
        scannedBytes = buffer.count
    }

    private func route(line: Data) {
        guard let message = try? JSONDecoder().decode(IncomingMessage.self, from: line) else {
            return
        }
        switch message {
        case .event(let event):
            enqueueEvent(event)
        case .response(let id, let error):
            guard let continuation = pending.removeValue(forKey: id) else { return }
            if let error {
                continuation.resume(
                    throwing: AgentClientError.rpc(code: error.code, message: error.message))
            } else {
                continuation.resume(returning: line)
            }
        case .other:
            break
        }
    }

    private func fail(id: UInt64, with error: Error) {
        pending.removeValue(forKey: id)?.resume(throwing: error)
    }

    private func failAllPending(with error: Error) {
        for (_, continuation) in pending {
            continuation.resume(throwing: error)
        }
        pending.removeAll()
    }
}

/// Claim-once flag, safe to touch from Network.framework callback queues.
private final class OnceFlag: @unchecked Sendable {
    private let lock = NSLock()
    private var claimed = false

    func tryClaim() -> Bool {
        lock.lock()
        defer { lock.unlock() }
        if claimed { return false }
        claimed = true
        return true
    }
}

private struct RequestEnvelope<P: Encodable>: Encodable {
    let jsonrpc: String
    let id: UInt64
    let method: String
    let params: P
}

private struct EmptyParams: Encodable {}

private struct ResponseEnvelope<T: Decodable>: Decodable {
    let result: T
}

/// What a line is and who it's for. Events decode completely here; a response's
/// result is left for its requester, which knows the type.
enum IncomingMessage: Decodable {
    struct RPCError: Decodable {
        let code: Int
        let message: String
    }

    case event(AgentEvent)
    case response(id: UInt64, error: RPCError?)
    case other

    private enum CodingKeys: String, CodingKey {
        case id, method, params, error
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        if let id = try container.decodeIfPresent(UInt64.self, forKey: .id) {
            self = .response(
                id: id, error: try container.decodeIfPresent(RPCError.self, forKey: .error))
        } else if try container.decodeIfPresent(String.self, forKey: .method) == "event" {
            self = .event(try container.decode(AgentEvent.self, forKey: .params))
        } else {
            self = .other
        }
    }
}

/// Result type for methods that return JSON null.
public struct VoidResult: Decodable {
    public init(from decoder: Decoder) throws {}
    public init() {}
}

// -- typed convenience API ----------------------------------------------------

public extension AgentClient {
    func hello() async throws -> Hello {
        try await request("hello")
    }

    func systemStatus() async throws -> SystemStatus {
        try await request("system.status")
    }

    func listRoots() async throws -> [Root] {
        try await request("roots.list")
    }

    func addRoot(path: String, settings: RootSettings? = nil) async throws -> Root {
        struct Params: Encodable {
            let path: String
            let settings: RootSettings?
        }
        return try await request("roots.add", params: Params(path: path, settings: settings))
    }

    func removeRoot(id: Int64) async throws {
        struct Params: Encodable {
            let root_id: Int64
        }
        let _: VoidResult = try await request("roots.remove", params: Params(root_id: id))
    }

    func updateRoot(id: Int64, settings: RootSettings? = nil, paused: Bool? = nil) async throws -> Root {
        struct Params: Encodable {
            let root_id: Int64
            let settings: RootSettings?
            let paused: Bool?
        }
        return try await request(
            "roots.update", params: Params(root_id: id, settings: settings, paused: paused))
    }

    func rescan(rootId: Int64) async throws {
        struct Params: Encodable {
            let root_id: Int64
        }
        let _: VoidResult = try await request("catalog.rescan", params: Params(root_id: rootId))
    }

    func queryCatalog(
        rootId: Int64, prefix: String? = nil, state: EntryState? = nil,
        cursor: String? = nil, limit: UInt32 = 500
    ) async throws -> CatalogQueryResult {
        struct Params: Encodable {
            let root_id: Int64
            let prefix: String?
            let state: EntryState?
            let cursor: String?
            let limit: UInt32
        }
        return try await request(
            "catalog.query",
            params: Params(root_id: rootId, prefix: prefix, state: state, cursor: cursor, limit: limit))
    }

    func startJob(op: JobOp, rootId: Int64? = nil, mountPoint: String? = nil) async throws -> JobInfo {
        struct Params: Encodable {
            let op: JobOp
            let root_id: Int64?
            let mount_point: String?
        }
        return try await request(
            "jobs.start", params: Params(op: op, root_id: rootId, mount_point: mountPoint))
    }

    func pauseJob(id: UInt64) async throws {
        struct Params: Encodable { let job_id: UInt64 }
        let _: VoidResult = try await request("jobs.pause", params: Params(job_id: id))
    }

    func resumeJob(id: UInt64) async throws {
        struct Params: Encodable { let job_id: UInt64 }
        let _: VoidResult = try await request("jobs.resume", params: Params(job_id: id))
    }

    func cancelJob(id: UInt64) async throws {
        struct Params: Encodable { let job_id: UInt64 }
        let _: VoidResult = try await request("jobs.cancel", params: Params(job_id: id))
    }

    func listVolumes() async throws -> [VolumeStatus] {
        try await request("volumes.list")
    }

    func listJobs() async throws -> [JobInfo] {
        try await request("jobs.list")
    }

    func listRules(rootId: Int64) async throws -> [Rule] {
        struct Params: Encodable { let root_id: Int64 }
        return try await request("rules.list", params: Params(root_id: rootId))
    }

    func setRules(rootId: Int64, rules: [Rule]) async throws {
        struct Params: Encodable {
            let root_id: Int64
            let rules: [Rule]
        }
        let _: VoidResult = try await request(
            "rules.set", params: Params(root_id: rootId, rules: rules))
    }

    func historyRuns(rootId: Int64? = nil, limit: UInt32 = 100) async throws -> [RunRecord] {
        struct Params: Encodable {
            let root_id: Int64?
            let limit: UInt32
        }
        return try await request("history.runs", params: Params(root_id: rootId, limit: limit))
    }

    func historySnapshots(rootId: Int64? = nil, limit: UInt32 = 1000) async throws
        -> [SnapshotRecord]
    {
        struct Params: Encodable {
            let root_id: Int64?
            let limit: UInt32
        }
        return try await request(
            "history.snapshots", params: Params(root_id: rootId, limit: limit))
    }

    func historyErrors(runId: Int64) async throws -> [RunErrorRecord] {
        struct Params: Encodable { let run_id: Int64 }
        return try await request("history.errors", params: Params(run_id: runId))
    }
}
