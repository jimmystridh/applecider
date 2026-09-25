import Foundation
import IPCKit
import ServiceManagement
import SwiftUI
import UserNotifications

/// One live file row in the Activity view.
struct ActiveFile: Identifiable, Equatable {
    let path: String
    var done: UInt64
    var size: UInt64
    var id: String { path }
}

@MainActor
final class AppModel: ObservableObject {
    let client = AgentClient()

    @Published var connected = false
    @Published var connectionError: String?

    @Published var roots: [Root] = []
    @Published var volumes: [VolumeStatus] = []
    @Published var jobs: [JobInfo] = []
    @Published var systemStatus: SystemStatus?

    @Published var entries: [Entry] = []
    @Published var stats: RootStats?
    @Published var stateFilter: EntryState?
    @Published var loadedRootId: Int64?

    /// Per-root caches so switching sidebar selection never blanks the UI;
    /// fresh data replaces cached data when queries return.
    private var entriesByRoot: [Int64: [Entry]] = [:]
    @Published var statsByRoot: [Int64: RootStats] = [:]
    @Published var rulesByRoot: [Int64: [Rule]] = [:]

    @Published var runs: [RunRecord] = []
    @Published var runErrors: [Int64: [RunErrorRecord]] = [:]
    @Published var snapshots: [SnapshotRecord] = []

    @Published var activeFiles: [ActiveFile] = []
    @Published var lastFinished: (job: UInt64, state: JobState, summary: RunSummary)?
    @Published var scanningRoots: Set<Int64> = []

    struct MeasureActivity: Equatable {
        var jobId: UInt64
        var filesSeen: UInt64
    }
    /// mount point → live measurement state
    @Published var measuring: [String: MeasureActivity] = [:]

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

    func connect() async {
        registerAgentService()
        requestNotificationAuth()
        var launchedAgent = false
        for attempt in 0..<10 {
            do {
                try await client.connect()
                _ = try await client.hello()
                connected = true
                connectionError = nil
                await refreshAll()
                listenForEvents()
                return
            } catch {
                // First failure: the agent probably isn't running. Refresh a
                // stale launchd registration, or else launch the copy embedded
                // in the bundle (design M1: child-process supervision) —
                // never both, or two agents would race for the catalog.
                if !launchedAgent {
                    launchedAgent = await reregisterAgentService() || launchBundledAgent()
                }
                connectionError = "\(error)"
                if !launchedAgent && attempt >= 1 {
                    break // nothing to wait for
                }
                try? await Task.sleep(nanoseconds: 400_000_000)
            }
        }
        connected = false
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

    private func listenForEvents() {
        Task {
            guard let stream = try? await client.events() else { return }
            // Batches arrive at ≤ 10 Hz regardless of how fast the agent
            // emits, so one main-actor pass handles each burst.
            for await batch in stream {
                for event in batch {
                    handle(event)
                }
            }
            connected = false
            connectionError = "Lost connection to the agent."
        }
    }

    private func handle(_ event: AgentEvent) {
        switch event {
        case .scanStarted(let rootId):
            scanningRoots.insert(rootId)
        case .scanProgress:
            break
        case .scanFinished(let rootId, let stats):
            scanningRoots.remove(rootId)
            statsByRoot[rootId] = stats
            if loadedRootId == rootId {
                self.stats = stats
                Task { await self.loadEntries() }
            }
        case .jobQueued(let job):
            jobs.append(job)
        case .jobStateChanged(let jobId, let state):
            if let index = jobs.firstIndex(where: { $0.id == jobId }) {
                jobs[index].state = state
            }
        case .fileStarted(_, let path, let size):
            activeFiles.append(ActiveFile(path: path, done: 0, size: size))
            if activeFiles.count > 32 {
                activeFiles.removeFirst(activeFiles.count - 32)
            }
        case .fileProgress(_, let path, let done, _):
            if let index = activeFiles.firstIndex(where: { $0.path == path }) {
                activeFiles[index].done = done
            }
        case .fileDone(_, let path), .fileSkipped(_, let path, _):
            activeFiles.removeAll { $0.path == path }
        case .jobError:
            break
        case .unitDone:
            break
        case .jobFinished(let jobId, let state, let summary):
            lastFinished = (jobId, state, summary)
            notifyIfWarranted(jobId: jobId, state: state, summary: summary)
            activeFiles.removeAll()
            // Covers finished, cancelled, and failed measurements alike.
            measuring = measuring.filter { $0.value.jobId != jobId }
            // The affected root's cached stats are stale now.
            if let job = jobs.first(where: { $0.id == jobId }), let rootId = job.rootId {
                statsByRoot.removeValue(forKey: rootId)
            }
            Task {
                await self.refreshRoots()
                await self.loadEntries()
            }
        case .measureProgress(let jobId, let mountPoint, let filesSeen):
            measuring[mountPoint] = MeasureActivity(jobId: jobId, filesSeen: filesSeen)
        case .volumeSnapshotTaken(let mountPoint, _):
            measuring.removeValue(forKey: mountPoint)
            Task { await self.refreshVolumes() }
        case .unknown:
            break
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
            if let result = try? await client.queryCatalog(rootId: root.id, limit: 1) {
                statsByRoot[root.id] = result.stats
            }
        }
    }

    func refreshVolumes() async {
        volumes = (try? await client.listVolumes()) ?? volumes
    }

    func refreshJobs() async {
        jobs = (try? await client.listJobs()) ?? jobs
        systemStatus = try? await client.systemStatus()
    }

    func select(rootId: Int64?) {
        loadedRootId = rootId
        guard let rootId else { return } // keep caches; nothing is displayed anyway
        // Show cached state immediately, then refresh in the background.
        entries = entriesByRoot[rootId] ?? []
        stats = statsByRoot[rootId]
        Task {
            await loadEntries()
            await loadRules(rootId: rootId)
        }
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
        do {
            try await client.setRules(rootId: rootId, rules: rules)
            rulesByRoot[rootId] = rules
        } catch {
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

    func loadEntries() async {
        guard let rootId = loadedRootId else { return }
        guard
            let result = try? await client.queryCatalog(
                rootId: rootId, state: stateFilter, limit: 2000)
        else { return }
        if stateFilter == nil {
            entriesByRoot[rootId] = result.entries
        }
        statsByRoot[rootId] = result.stats
        if loadedRootId == rootId {
            entries = result.entries
            stats = result.stats
        }
    }

    // -- actions ---------------------------------------------------------------

    func addLocation(path: String) async throws {
        let root = try await client.addRoot(path: path)
        await refreshRoots()
        select(rootId: root.id)
    }

    func removeLocation(id: Int64) async {
        try? await client.removeRoot(id: id)
        entriesByRoot.removeValue(forKey: id)
        statsByRoot.removeValue(forKey: id)
        if loadedRootId == id {
            loadedRootId = nil
            entries = []
            stats = nil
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
        measuring[mountPoint] = MeasureActivity(jobId: job.id, filesSeen: 0)
        await refreshJobs()
    }

    func cancelMeasure(mountPoint: String) async {
        guard let activity = measuring[mountPoint] else { return }
        try? await client.cancelJob(id: activity.jobId)
    }

    func rescan(rootId: Int64) async {
        try? await client.rescan(rootId: rootId)
    }
}

func formatBytes(_ bytes: UInt64) -> String {
    ByteCountFormatter.string(fromByteCount: Int64(bytes), countStyle: .file)
}
