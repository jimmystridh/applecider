import Foundation
import IPCKit
import ServiceManagement
import SwiftUI
import UserNotifications

/// Activity that changes many times a second while a job runs. Separate from
/// `AppModel` so those updates don't redraw the sidebar and the file table.
@MainActor
final class LiveActivity: ObservableObject {
    @Published private(set) var state = LiveState()

    func apply(_ events: [AgentEvent]) {
        update { state in events.forEach { state.apply($0) } }
    }

    func update(_ change: (inout LiveState) -> Void) {
        var next = state
        change(&next)
        if next != state {
            state = next
        }
    }
}

struct EntryQuery: Equatable {
    var rootId: Int64
    var state: EntryState?
    var pathPrefix = ""

    var isUnfiltered: Bool { state == nil && pathPrefix.isEmpty }
}

@MainActor
final class AppModel: ObservableObject {
    let client = AgentClient()
    let live = LiveActivity()

    @Published var connected = false
    @Published var connectionError: String?

    @Published var roots: [Root] = []
    @Published var volumes: [VolumeStatus] = []
    @Published var jobs: [JobInfo] = []

    @Published var entries: [Entry] = []
    @Published private(set) var query: EntryQuery?
    @Published private(set) var isLoadingEntries = false
    private var nextCursor: String?
    private var isLoadingMore = false
    private static let pageSize = 1000
    /// The agent's cap on one query.
    private static let maxPageSize = 5000

    var hasMoreEntries: Bool { nextCursor != nil }
    var stats: RootStats? { query.flatMap { statsByRoot[$0.rootId] } }

    /// Per-root caches so switching sidebar selection never blanks the UI;
    /// fresh data replaces cached data when queries return.
    private var firstPageByRoot: [Int64: CatalogQueryResult] = [:]
    @Published var statsByRoot: [Int64: RootStats] = [:]
    @Published var rulesByRoot: [Int64: [Rule]] = [:]

    @Published var runs: [RunRecord] = []
    @Published var runErrors: [Int64: [RunErrorRecord]] = [:]
    @Published var snapshots: [SnapshotRecord] = []

    @Published var lastFinished: (job: UInt64, state: JobState, summary: RunSummary)?
    @Published var scanningRoots: Set<Int64> = []

    var totalSavedBytes: UInt64 {
        // Root stats are fetched per selection; the dashboard sums volumes.
        volumes.compactMap(\.latestSnapshot).map(\.savedBytes).reduce(0, +)
    }

    @Published var agentServiceStatus: String = "not registered"

    private static let agentPlist = "se.stridh.applecider.agent.plist"

    /// Register the bundled agent as a launchd LaunchAgent (design M3): it
    /// then starts at login and is restarted on crash, so scheduled sweeps
    /// survive reboots. Child-process spawning remains the fallback.
    private func registerAgentService() {
        guard Bundle.main.bundleURL.pathExtension == "app" else {
            agentServiceStatus = "dev build (child process)"
            return
        }
        let service = SMAppService.agent(plistName: Self.agentPlist)
        switch service.status {
        case .enabled:
            agentServiceStatus = "runs at login"
        case .requiresApproval:
            agentServiceStatus = "waiting for approval in System Settings → Login Items"
        default:
            do {
                try service.register()
                agentServiceStatus =
                    service.status == .enabled
                    ? "runs at login"
                    : "waiting for approval in System Settings → Login Items"
            } catch {
                agentServiceStatus = "registration failed (falling back to child process)"
            }
        }
    }

    /// An enabled registration whose agent isn't answering was likely made by
    /// a build with a different code signature (every ad-hoc build differs):
    /// launchd then refuses to spawn this build's agent. Registering again
    /// adopts the current signature. Returns whether launchd now runs it.
    private func reregisterAgentService() async -> Bool {
        guard Bundle.main.bundleURL.pathExtension == "app" else { return false }
        let service = SMAppService.agent(plistName: Self.agentPlist)
        guard service.status == .enabled else { return false }
        do {
            try await service.unregister()
            try service.register()
        } catch {
            agentServiceStatus = "re-registration failed (falling back to child process)"
            return false
        }
        registerAgentService()
        return service.status == .enabled
    }

    private var isConnecting = false

    func connect() async {
        guard !connected, !isConnecting else { return }
        isConnecting = true
        defer { isConnecting = false }
        registerAgentService()
        requestNotificationAuth()
        var launchedAgent = false
        for attempt in 0..<10 {
            if await tryConnect() { return }
            // First failure: the agent probably isn't running. Refresh a
            // stale launchd registration, or else launch the copy embedded
            // in the bundle (design M1: child-process supervision) —
            // never both, or two agents would race for the catalog.
            if !launchedAgent {
                launchedAgent = await reregisterAgentService() || launchBundledAgent()
            }
            if !launchedAgent && attempt >= 1 {
                break // nothing to wait for
            }
            try? await Task.sleep(nanoseconds: 400_000_000)
        }
    }

    private func tryConnect() async -> Bool {
        do {
            try await client.connect()
            _ = try await client.hello()
            let events = try await client.events()
            connected = true
            connectionError = nil
            live.update { $0 = LiveState() }
            scanningRoots = []
            listen(to: events)
            await refreshAll()
            await loadEntries()
            return true
        } catch {
            connectionError = "\(error)"
            return false
        }
    }

    /// launchd restarts a crashed or upgraded agent by itself, so wait for
    /// that before `connect` resorts to registering it again.
    private func reconnect() async {
        for _ in 0..<15 {
            try? await Task.sleep(nanoseconds: 1_000_000_000)
            if connected { return }
            if !isConnecting, await tryConnect() { return }
        }
        await connect()
    }

    /// Start `Contents/MacOS/ciderd` from the app bundle. Returns false when
    /// running outside a bundle (plain `swift run`), where the agent must be
    /// started by hand.
    private func launchBundledAgent() -> Bool {
        guard let url = Bundle.main.url(forAuxiliaryExecutable: "ciderd") else {
            return false
        }
        let process = Process()
        process.executableURL = url
        do {
            try process.run()
            return true
        } catch {
            connectionError = "couldn't start the agent: \(error)"
            return false
        }
    }

    private func listen(to events: AsyncStream<[AgentEvent]>) {
        Task {
            // Batches arrive at ≤ 10 Hz regardless of how fast the agent
            // emits, so one main-actor pass handles each burst.
            for await batch in events {
                live.apply(batch)
                for event in batch {
                    handle(event)
                }
            }
            connected = false
            connectionError = "Lost connection to the agent."
            await reconnect()
        }
    }

    private func handle(_ event: AgentEvent) {
        switch event {
        case .scanStarted(let rootId):
            scanningRoots.insert(rootId)
        case .scanFinished(let rootId, let stats):
            scanningRoots.remove(rootId)
            statsByRoot[rootId] = stats
            if query?.rootId == rootId {
                Task { await self.loadEntries() }
            }
        case .jobQueued(let job):
            if !jobs.contains(where: { $0.id == job.id }) {
                jobs.append(job)
            }
        case .jobStateChanged(let jobId, let state):
            if let index = jobs.firstIndex(where: { $0.id == jobId }) {
                jobs[index].state = state
            }
        case .jobFinished(let jobId, let state, let summary):
            lastFinished = (jobId, state, summary)
            notifyIfWarranted(jobId: jobId, state: state, summary: summary)
            let rootId = jobs.first { $0.id == jobId }?.rootId
            Task {
                await self.refreshRoots()
                if let rootId { await self.refreshStats(rootId: rootId) }
                await self.loadEntries()
                await self.loadHistory()
            }
        case .volumeSnapshotTaken:
            Task { await self.refreshVolumes() }
        case .scanProgress, .fileStarted, .fileProgress, .fileDone, .fileSkipped, .jobError,
            .unitDone, .measureProgress, .unknown:
            break // LiveActivity's business, if anyone's
        }
    }

    // -- data loading ---------------------------------------------------------

    func refreshAll() async {
        await refreshRoots()
        await refreshVolumes()
        await refreshJobs()
    }

    func refreshRoots() async {
        roots = (try? await client.listRoots()) ?? roots
        // Keep the sidebar status lines warm.
        for root in roots where statsByRoot[root.id] == nil {
            await refreshStats(rootId: root.id)
        }
    }

    private func refreshStats(rootId: Int64) async {
        if let result = try? await client.queryCatalog(rootId: rootId, limit: 1) {
            statsByRoot[rootId] = result.stats
        }
    }

    func refreshVolumes() async {
        volumes = (try? await client.listVolumes()) ?? volumes
    }

    func refreshJobs() async {
        jobs = (try? await client.listJobs()) ?? jobs
    }

    func select(rootId: Int64?) {
        guard let rootId else {
            query = nil // keep caches; nothing is displayed anyway
            return
        }
        show(EntryQuery(rootId: rootId, state: query?.state))
        Task { await loadRules(rootId: rootId) }
    }

    func setStateFilter(_ state: EntryState?) {
        guard var next = query, next.state != state else { return }
        next.state = state
        show(next)
    }

    func setPathPrefix(_ prefix: String) {
        guard var next = query, next.pathPrefix != prefix else { return }
        next.pathPrefix = prefix
        show(next)
    }

    /// Display a new query: cached rows at once when there are any, fresh ones
    /// when the agent answers.
    private func show(_ next: EntryQuery) {
        query = next
        let cached = next.isUnfiltered ? firstPageByRoot[next.rootId] : nil
        entries = cached?.entries ?? []
        nextCursor = cached?.nextCursor
        Task { await loadEntries() }
    }

    func loadRules(rootId: Int64) async {
        if let rules = try? await client.listRules(rootId: rootId) {
            rulesByRoot[rootId] = rules
        }
    }

    /// Flip a row's tri-state: excluded rows get an explicit include rule (it
    /// also overrides glob presets), included rows get an exclude rule. The
    /// engine rescans and the catalog refresh follows via ScanFinished.
    func toggleExclusion(rootId: Int64, relPath: String, currentlyExcluded: Bool) async {
        var rules: [Rule]
        if let cached = rulesByRoot[rootId] {
            rules = cached
        } else {
            rules = (try? await client.listRules(rootId: rootId)) ?? []
        }
        rules.removeAll { $0.matchKind == .path && $0.pattern == relPath }
        rules.append(
            Rule(
                pattern: relPath,
                matchKind: .path,
                action: currentlyExcluded ? .include : .exclude))
        // Show the change now: the rescan that confirms it can take minutes on
        // a large location.
        let previous = entries
        if query?.rootId == rootId, let index = entries.firstIndex(where: { $0.relPath == relPath }) {
            entries[index].state = currentlyExcluded ? .ready : .excluded
            entries[index].reason = nil
        }
        do {
            try await setRules(rootId: rootId, rules: rules)
        } catch {
            if query?.rootId == rootId { entries = previous }
            connectionError = "\(error)"
        }
    }

    func setRules(rootId: Int64, rules: [Rule]) async throws {
        try await client.setRules(rootId: rootId, rules: rules)
        rulesByRoot[rootId] = rules
    }

    func loadHistory() async {
        runs = (try? await client.historyRuns(limit: 100)) ?? runs
        snapshots = (try? await client.historySnapshots(limit: 2000)) ?? snapshots
    }

    func loadErrors(runId: Int64) async {
        runErrors[runId] = (try? await client.historyErrors(runId: runId)) ?? []
    }

    /// Reload what's on screen, keeping as many rows as were already loaded so
    /// that a refresh doesn't throw away the scroll position.
    func loadEntries() async {
        guard let query else { return }
        isLoadingEntries = true
        let limit = min(max(entries.count, Self.pageSize), Self.maxPageSize)
        let result = try? await client.queryCatalog(
            rootId: query.rootId, prefix: query.pathPrefix.isEmpty ? nil : query.pathPrefix,
            state: query.state, limit: UInt32(limit))
        if let result {
            statsByRoot[query.rootId] = result.stats
            if query.isUnfiltered {
                firstPageByRoot[query.rootId] = result
            }
        }
        guard query == self.query else { return } // a newer query is loading
        isLoadingEntries = false
        guard let result else { return }
        nextCursor = result.nextCursor
        if entries != result.entries {
            entries = result.entries
        }
    }

    func loadMoreEntries() async {
        guard let query, let cursor = nextCursor, !isLoadingMore else { return }
        isLoadingMore = true
        defer { isLoadingMore = false }
        guard
            let result = try? await client.queryCatalog(
                rootId: query.rootId, prefix: query.pathPrefix.isEmpty ? nil : query.pathPrefix,
                state: query.state, cursor: cursor, limit: UInt32(Self.pageSize)),
            query == self.query, cursor == nextCursor
        else { return }
        nextCursor = result.nextCursor
        entries += result.entries
    }

    // -- actions ---------------------------------------------------------------

    func addLocation(path: String) async throws -> Root {
        let root = try await client.addRoot(path: path)
        await refreshRoots()
        return root
    }

    func removeLocation(id: Int64) async {
        try? await client.removeRoot(id: id)
        firstPageByRoot.removeValue(forKey: id)
        statsByRoot.removeValue(forKey: id)
        if query?.rootId == id {
            query = nil
            entries = []
        }
        await refreshRoots()
    }

    func updateSettings(rootId: Int64, settings: RootSettings) async throws {
        _ = try await client.updateRoot(id: rootId, settings: settings)
        await refreshRoots()
    }

    func compress(rootId: Int64) async {
        _ = try? await client.startJob(op: .compress, rootId: rootId)
        await refreshJobs()
    }

    func decompress(rootId: Int64) async {
        _ = try? await client.startJob(op: .decompress, rootId: rootId)
        await refreshJobs()
    }

    func migrate(rootId: Int64) async {
        _ = try? await client.startJob(op: .migrate, rootId: rootId)
        await refreshJobs()
    }

    // -- notifications ----------------------------------------------------------

    private func requestNotificationAuth() {
        guard Bundle.main.bundleURL.pathExtension == "app" else { return }
        UNUserNotificationCenter.current().requestAuthorization(options: [.alert, .sound]) {
            _, _ in
        }
    }

    /// Design §7: notify for finished scheduled sweeps, and for manual runs
    /// only when the app isn't frontmost. Quiet no-op runs stay silent.
    private func notifyIfWarranted(jobId: UInt64, state: JobState, summary: RunSummary) {
        guard Bundle.main.bundleURL.pathExtension == "app" else { return }
        guard state == .finished || state == .failed else { return }
        guard let job = jobs.first(where: { $0.id == jobId }),
            job.op == .compress || job.op == .migrate
        else { return }
        guard job.trigger == .schedule || !NSApp.isActive else { return }
        guard summary.filesCompressed > 0 || summary.errorCount > 0 else { return }

        let rootName =
            job.rootId.flatMap { id in roots.first { $0.id == id }?.name } ?? "location"
        let content = UNMutableNotificationContent()
        content.title = state == .failed ? "Sweep failed: \(rootName)" : "Swept \(rootName)"
        let saved = summary.bytesBefore >= summary.bytesAfter
            ? summary.bytesBefore - summary.bytesAfter : 0
        var body = "\(summary.filesCompressed) files compressed, \(formatBytes(saved)) reclaimed"
        if summary.errorCount > 0 {
            body += ", \(summary.errorCount) errors"
        }
        content.body = body
        UNUserNotificationCenter.current().add(
            UNNotificationRequest(
                identifier: UUID().uuidString, content: content, trigger: nil))
    }

    func measure(mountPoint: String) async {
        guard let job = try? await client.startJob(op: .measure, mountPoint: mountPoint) else {
            return
        }
        // Immediate feedback; MeasureProgress events take over from here.
        live.update { $0.measuring[mountPoint] = MeasureActivity(jobId: job.id, filesSeen: 0) }
        await refreshJobs()
    }

    func cancelMeasure(mountPoint: String) async {
        guard let activity = live.state.measuring[mountPoint] else { return }
        try? await client.cancelJob(id: activity.jobId)
    }

    func rescan(rootId: Int64) async {
        try? await client.rescan(rootId: rootId)
    }
}

private let byteFormatter: ByteCountFormatter = {
    let formatter = ByteCountFormatter()
    formatter.countStyle = .file
    formatter.allowsNonnumericFormatting = false
    return formatter
}()

@MainActor
func formatBytes(_ bytes: UInt64) -> String {
    byteFormatter.string(fromByteCount: Int64(clamping: bytes))
}

extension JobInfo {
    var isActive: Bool { state == .queued || state == .running || state == .paused }
}

extension JobOp {
    var activeLabel: String {
        switch self {
        case .compress: return "Compressing"
        case .decompress: return "Decompressing"
        case .migrate: return "Migrating"
        case .measure: return "Measuring"
        }
    }

    var label: String {
        switch self {
        case .compress: return "Compress"
        case .decompress: return "Decompress"
        case .migrate: return "Migrate"
        case .measure: return "Measure volume"
        }
    }
}

extension AppModel {
    func activeJob(rootId: Int64) -> JobInfo? {
        let active = jobs.filter { $0.rootId == rootId && $0.isActive }
        return active.first { $0.state != .queued } ?? active.first
    }
}
