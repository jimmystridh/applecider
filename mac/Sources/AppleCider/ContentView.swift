import AppKit
import IPCKit
import SwiftUI

enum SidebarSelection: Hashable {
    case dashboard
    case activity
    case history
    case root(Int64)
}

struct ContentView: View {
    @EnvironmentObject private var model: AppModel
    @State private var selection: SidebarSelection? = .dashboard
    @State private var removing: Root?

    var body: some View {
        NavigationSplitView {
            List(selection: $selection) {
                Section("Overview") {
                    Label("Dashboard", systemImage: "gauge")
                        .tag(SidebarSelection.dashboard)
                    Label("Activity", systemImage: "clock.arrow.circlepath")
                        .badge(model.jobs.filter(\.isActive).count)
                        .tag(SidebarSelection.activity) // tag must be outermost or List selection ignores the row
                    Label("History", systemImage: "list.bullet.rectangle")
                        .tag(SidebarSelection.history)
                }
                Section("Locations") {
                    ForEach(model.roots) { root in
                        SidebarRootRow(root: root)
                        .tag(SidebarSelection.root(root.id))
                        .contextMenu {
                            Button("Compress Now") { Task { await model.compress(rootId: root.id) } }
                            Button("Rescan") { Task { await model.rescan(rootId: root.id) } }
                            Divider()
                            Button("Remove Location…", role: .destructive) { removing = root }
                        }
                    }
                }
            }
            .navigationSplitViewColumnWidth(min: 200, ideal: 230)
            .toolbar {
                Button {
                    addLocation()
                } label: {
                    Label("Add Location…", systemImage: "plus")
                }
                .help("Add a folder to manage")
            }
        } detail: {
            if !model.connected, let error = model.connectionError {
                VStack {
                    ContentUnavailableCompat(
                        title: "Agent not running",
                        message:
                            "The background agent isn't answering. Outside the app bundle, start it with `cargo run -p ciderd`.\n\(error)")
                    Button("Try Again") { Task { await model.connect() } }
                        .padding(.bottom, 40)
                }
            } else if model.connected && model.roots.isEmpty {
                WelcomeView(onAdd: addLocation)
            } else {
                switch selection {
                case .dashboard, nil:
                    DashboardView()
                case .activity:
                    ActivityView()
                case .history:
                    HistoryView()
                case .root(let id):
                    if let root = model.roots.first(where: { $0.id == id }) {
                        LocationView(root: root)
                            .id(id)
                    } else {
                        ContentUnavailableCompat(title: "No location selected", message: "")
                    }
                }
            }
        }
        .onChange(of: selection) { newValue in
            if case .root(let id) = newValue {
                model.select(rootId: id)
            } else {
                model.select(rootId: nil)
            }
        }
        .confirmationDialog(
            "Stop managing “\(removing?.name ?? "")”?",
            isPresented: Binding(get: { removing != nil }, set: { if !$0 { removing = nil } }),
            presenting: removing
        ) { root in
            Button("Remove Location", role: .destructive) {
                Task { await model.removeLocation(id: root.id) }
            }
        } message: { _ in
            Text(
                "Its schedule, rules, and history are deleted. Your files are not touched, and compressed files stay compressed."
            )
        }
        .frame(minWidth: 820, minHeight: 480)
    }

    private func addLocation() {
        let panel = NSOpenPanel()
        panel.canChooseDirectories = true
        panel.canChooseFiles = true
        panel.allowsMultipleSelection = false
        panel.message = "Choose a folder to keep compressed"
        panel.prompt = "Manage"
        guard panel.runModal() == .OK, let url = panel.url else { return }
        Task {
            do {
                selection = .root(try await model.addLocation(path: url.path).id)
            } catch {
                let alert = NSAlert()
                alert.messageText = "Can't manage this folder"
                alert.informativeText = "\(error)"
                alert.runModal()
            }
        }
    }
}

struct SidebarRootRow: View {
    @EnvironmentObject private var model: AppModel
    let root: Root

    var body: some View {
        VStack(alignment: .leading, spacing: 3) {
            Text(root.name).fontWeight(.medium)
            if model.scanningRoots.contains(root.id) {
                ScanStatus(rootId: root.id)
            } else if let job = model.activeJob(rootId: root.id) {
                SidebarJobStatus(job: job)
            } else if let stats = model.statsByRoot[root.id], stats.files > 0 {
                ProgressView(value: Double(stats.compressedFiles), total: Double(stats.files))
                    .controlSize(.small)
                Text(
                    "\(stats.compressedFiles * 100 / stats.files)% compressed · saved \(formatBytes(stats.savedBytes))"
                )
                .font(.caption).foregroundStyle(.secondary).monospacedDigit()
            } else {
                Text(root.path).font(.caption).foregroundStyle(.secondary)
                    .lineLimit(1).truncationMode(.middle)
            }
        }
    }
}

struct ScanStatus: View {
    @EnvironmentObject private var live: LiveActivity
    let rootId: Int64

    var body: some View {
        let seen = live.state.scannedFiles[rootId]
        Text(seen.map { "Scanning… \($0.formatted()) files" } ?? "Scanning…")
            .font(.caption).foregroundStyle(.secondary).monospacedDigit()
    }
}

private struct SidebarJobStatus: View {
    @EnvironmentObject private var live: LiveActivity
    let job: JobInfo

    var body: some View {
        let fraction = live.state.progress[job.id]?.fraction(for: job.op)
        if let fraction {
            ProgressView(value: fraction).controlSize(.small)
        }
        Text(label(fraction)).font(.caption).foregroundStyle(.secondary).monospacedDigit()
    }

    private func label(_ fraction: Double?) -> String {
        switch job.state {
        case .queued: return "Waiting for another job…"
        case .paused: return "Paused"
        default:
            let percent = fraction.map { " \(Int($0 * 100))%" } ?? ""
            return "\(job.op.activeLabel)…\(percent)"
        }
    }
}

/// One job's progress and controls, for the Activity and Location views.
struct JobProgressRow: View {
    @EnvironmentObject private var model: AppModel
    @EnvironmentObject private var live: LiveActivity
    let job: JobInfo
    let title: String

    var body: some View {
        let progress = live.state.progress[job.id]
        VStack(alignment: .leading, spacing: 4) {
            HStack {
                Text(title).fontWeight(.medium)
                Text(detail(progress)).foregroundStyle(.secondary).monospacedDigit()
                Spacer()
                controls
            }
            if let progress {
                ProgressView(value: progress.fraction(for: job.op))
            } else if job.state == .running {
                ProgressView().progressViewStyle(.linear)
            }
        }
    }

    @ViewBuilder private var controls: some View {
        if job.state == .running {
            Button("Pause") { Task { try? await model.client.pauseJob(id: job.id) } }
        } else if job.state == .paused {
            Button("Resume") { Task { try? await model.client.resumeJob(id: job.id) } }
        }
        Button("Cancel") { Task { try? await model.client.cancelJob(id: job.id) } }
    }

    private func detail(_ progress: JobProgress?) -> String {
        if job.state == .queued { return "Waiting for another job…" }
        guard let progress else {
            return job.state == .paused ? "Paused" : "Looking for changes…"
        }
        let prefix = job.state == .paused ? "Paused · " : ""
        let percent = Int(progress.fraction(for: job.op) * 100)
        return
            "\(prefix)\(percent)% of \(progress.filesTotal.formatted()) files (\(formatBytes(progress.bytesTotal)))"
    }
}

/// Simple stand-in for ContentUnavailableView (macOS 14+ only).
struct ContentUnavailableCompat: View {
    let title: String
    let message: String

    var body: some View {
        VStack(spacing: 8) {
            Image(systemName: "archivebox").font(.largeTitle).foregroundStyle(.secondary)
            Text(title).font(.title3).fontWeight(.semibold)
            if !message.isEmpty {
                Text(message).font(.callout).foregroundStyle(.secondary)
                    .multilineTextAlignment(.center)
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }
}

// -- Location -----------------------------------------------------------------

/// First-launch experience (design §7): explain the mechanism, add a folder.
struct WelcomeView: View {
    let onAdd: () -> Void

    var body: some View {
        VStack(spacing: 14) {
            Image(systemName: "archivebox.fill")
                .font(.system(size: 44))
                .foregroundStyle(.tint)
            Text("Welcome to Apple Cider").font(.title2).fontWeight(.semibold)
            Text(
                """
                Apple Cider keeps folders transparently compressed with APFS — the same \
                mechanism macOS uses for its own system files. Files stay byte-identical \
                to every app; they just take less space on disk.

                Pick a folder to manage, then give it a schedule so new files are \
                compressed automatically in the background.
                """
            )
            .frame(maxWidth: 440)
            .multilineTextAlignment(.center)
            .foregroundStyle(.secondary)
            Button("Choose a Folder…", action: onAdd)
                .controlSize(.large)
                .keyboardShortcut(.defaultAction)
            Text("Cloud-synced folders (iCloud Drive, Google Drive, Dropbox) are protected automatically.")
                .font(.caption)
                .foregroundStyle(.tertiary)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .padding()
    }
}

struct LocationView: View {
    @EnvironmentObject private var model: AppModel
    let root: Root
    @State private var showingSettings = false
    @State private var confirmingMigrate = false
    @State private var confirmingLargeSweep = false
    @State private var confirmingDecompress = false
    @State private var pathPrefix = ""

    /// Above this many candidate files, warn about rewrite/backup cost first.
    private static let largeSweepThreshold: UInt64 = 10_000

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            header
            if let job = model.activeJob(rootId: root.id) {
                JobProgressRow(job: job, title: job.op.activeLabel)
                    .font(.callout)
                    .padding([.horizontal, .bottom])
            }
            Divider()
            filterBar
            table
            footer
        }
        .toolbar {
            Button("Compress Now") {
                if (model.stats?.readyFiles ?? 0) >= Self.largeSweepThreshold {
                    confirmingLargeSweep = true
                } else {
                    Task { await model.compress(rootId: root.id) }
                }
            }
            .keyboardShortcut("r")
            .disabled(model.activeJob(rootId: root.id) != nil)
            Button {
                showingSettings = true
            } label: {
                Label("Settings…", systemImage: "gearshape")
            }
            .help("Schedule and compression settings for this location")
            Menu {
                Button("Decompress…") { confirmingDecompress = true }
                Button("Migrate to Current Algorithm…") { confirmingMigrate = true }
                Button("Rescan") { Task { await model.rescan(rootId: root.id) } }
            } label: {
                Label("More", systemImage: "ellipsis.circle")
            }
        }
        .sheet(isPresented: $showingSettings) {
            LocationSettingsView(root: root)
        }
        .alert(
            "Compress \((model.stats?.readyFiles ?? 0).formatted()) files?",
            isPresented: $confirmingLargeSweep
        ) {
            Button("Compress") { Task { await model.compress(rootId: root.id) } }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text(
                "Each compressed file is rewritten on disk. Time Machine and other backup tools will treat all of them as changed and re-copy them on the next backup."
            )
        }
        .alert(
            "Decompress \((model.stats?.compressedFiles ?? 0).formatted()) files?",
            isPresented: $confirmingDecompress
        ) {
            Button("Decompress", role: .destructive) {
                Task { await model.decompress(rootId: root.id) }
            }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text(
                "Every compressed file in this location is rewritten at full size, which takes about \(formatBytes(model.stats?.savedBytes ?? 0)) more disk space."
            )
        }
        .alert("Migrate compressed files?", isPresented: $confirmingMigrate) {
            Button("Migrate") { Task { await model.migrate(rootId: root.id) } }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text(
                "Every compressed file is decompressed and re-compressed with \(root.settings.algorithm.rawValue.uppercased()), one batch at a time. Free disk space is checked before each batch."
            )
        }
        .searchable(text: $pathPrefix, prompt: "Path starts with")
        .task(id: pathPrefix) {
            // Superseded by the next keystroke, which cancels this task.
            guard (try? await Task.sleep(nanoseconds: 250_000_000)) != nil else { return }
            model.setPathPrefix(pathPrefix)
        }
        .navigationTitle(root.name)
    }

    private var footer: some View {
        HStack(spacing: 16) {
            Text(
                "Schedule: \(scheduleDescription(root.settings.schedule)) · \(root.settings.algorithm.rawValue.uppercased()) · verify \(root.settings.verify ? "on" : "off")"
            )
            Spacer()
            if !model.entries.isEmpty {
                Text(
                    model.hasMoreEntries
                        ? "First \(model.entries.count.formatted()) items · scroll for more"
                        : "\(model.entries.count.formatted()) items"
                )
                .monospacedDigit()
            }
            if root.settings.schedule == .manual {
                Button("Set up a schedule…") { showingSettings = true }
                    .buttonStyle(.link)
            }
        }
        .font(.caption)
        .foregroundStyle(.secondary)
        .padding(.horizontal)
        .padding(.vertical, 6)
        .background(.quaternary.opacity(0.3))
    }

    private var header: some View {
        HStack(spacing: 24) {
            VStack(alignment: .leading) {
                Text(root.path).font(.system(.callout, design: .monospaced))
                    .lineLimit(1).truncationMode(.middle)
                if let stats = model.stats {
                    Text("\(stats.files.formatted()) files").font(.caption).foregroundStyle(.secondary)
                }
            }
            Spacer()
            if let stats = model.stats {
                stat(formatBytes(stats.savedBytes), "saved")
                stat(percentCompressed(stats), "compressed")
            }
        }
        .padding()
    }

    private func percentCompressed(_ stats: RootStats) -> String {
        guard stats.files > 0 else { return "—" }
        return "\(stats.compressedFiles * 100 / stats.files)%"
    }

    private func stat(_ value: String, _ label: String) -> some View {
        VStack(alignment: .trailing) {
            Text(value).font(.title3).fontWeight(.semibold).monospacedDigit()
            Text(label).font(.caption).textCase(.uppercase).foregroundStyle(.secondary)
        }
    }

    private var filterBar: some View {
        Picker("Filter", selection: filterBinding) {
            Text("All").tag(EntryState?.none)
            ForEach(EntryState.allCases, id: \.self) { state in
                Text(state.label).tag(EntryState?.some(state))
            }
        }
        .pickerStyle(.segmented)
        .labelsHidden()
        .padding(.horizontal)
        .padding(.vertical, 8)
    }

    private var filterBinding: Binding<EntryState?> {
        Binding(
            get: { model.query?.state },
            set: { model.setStateFilter($0) })
    }

    private var table: some View {
        Table(model.entries) {
            TableColumn("") { entry in
                Toggle("Compress \(entry.relPath)", isOn: includeBinding(entry))
                    .toggleStyle(.checkbox)
                    .labelsHidden()
                    .help(
                        entry.state == .excluded
                            ? "Excluded — check to include again"
                            : "Included — uncheck to exclude from compression")
            }
            .width(24)
            TableColumn("Name") { entry in
                HStack(spacing: 5) {
                    Image(systemName: entry.isDir ? "folder" : "doc")
                        .foregroundStyle(.secondary)
                        .font(.caption)
                    Text(entry.relPath.isEmpty ? root.name : entry.relPath)
                        .lineLimit(1).truncationMode(.middle)
                        .help(entry.relPath)
                }
                .onAppear {
                    if entry.id == model.entries.last?.id {
                        Task { await model.loadMoreEntries() }
                    }
                }
            }
            .width(min: 200, ideal: 420)
            TableColumn("Status") { entry in
                if entry.isDir {
                    if entry.state == .excluded {
                        StatusChip(state: .excluded, reason: nil)
                    }
                } else {
                    StatusChip(state: entry.state, reason: entry.reason)
                }
            }
            .width(115)
            TableColumn("Size") { entry in
                if !entry.isDir {
                    Text(formatBytes(entry.size)).monospacedDigit()
                }
            }
            .width(70)
            TableColumn("On disk") { entry in
                if !entry.isDir {
                    Text(formatBytes(entry.onDiskSize)).monospacedDigit()
                }
            }
            .width(70)
            TableColumn("Saved") { entry in
                if !entry.isDir {
                    Text(savedPercent(entry)).monospacedDigit()
                }
            }
            .width(45)
        }
        .overlay {
            if model.entries.isEmpty {
                if model.isLoadingEntries {
                    ProgressView()
                } else {
                    ContentUnavailableCompat(
                        title: "Nothing to show",
                        message: model.query?.isUnfiltered == false
                            ? "No files match this filter." : "This location has no files yet.")
                }
            }
        }
    }

    private func includeBinding(_ entry: Entry) -> Binding<Bool> {
        Binding(
            get: { entry.state != .excluded },
            set: { _ in
                Task {
                    await model.toggleExclusion(
                        rootId: root.id,
                        relPath: entry.relPath,
                        currentlyExcluded: entry.state == .excluded)
                }
            })
    }

    private func savedPercent(_ entry: Entry) -> String {
        guard entry.state == .compressed, entry.size > 0, entry.onDiskSize < entry.size else {
            return "—"
        }
        return "\((entry.size - entry.onDiskSize) * 100 / entry.size)%"
    }
}

struct StatusChip: View {
    let state: EntryState
    let reason: String?

    var color: Color {
        switch state {
        case .compressed: return .green
        case .ready: return .blue
        case .wont, .excluded: return .gray
        case .error: return .red
        }
    }

    var body: some View {
        HStack(spacing: 5) {
            Circle().fill(color).frame(width: 7, height: 7)
            Text(state.label).font(.caption)
        }
        .help(reason ?? "")
    }
}

// -- Activity -------------------------------------------------------------------

struct ActivityView: View {
    @EnvironmentObject private var model: AppModel

    var body: some View {
        let active = model.jobs.filter(\.isActive)
        let past = model.jobs.filter { !$0.isActive }.suffix(50).reversed()
        List {
            Section("Now") {
                if active.isEmpty {
                    Text("Nothing running.").foregroundStyle(.secondary)
                }
                ForEach(active) { job in
                    JobProgressRow(job: job, title: title(job))
                }
            }
            ActiveFilesSection()
            if let finished = model.lastFinished {
                Section("Last run") {
                    Text(summaryLine(finished))
                }
            }
            if !past.isEmpty {
                Section("Earlier") {
                    ForEach(past) { job in
                        HStack {
                            Text(title(job))
                            Spacer()
                            StatusBadge(status: job.state.rawValue)
                        }
                    }
                }
            }
        }
        .navigationTitle("Activity")
        .task { await model.refreshJobs() }
    }

    private func title(_ job: JobInfo) -> String {
        let root = job.rootId.flatMap { id in model.roots.first { $0.id == id }?.name }
        return root.map { "\(job.op.label) \($0)" } ?? job.op.label
    }

    private func summaryLine(
        _ finished: (job: UInt64, state: JobState, summary: RunSummary)
    ) -> String {
        let s = finished.summary
        let saved = s.bytesBefore >= s.bytesAfter ? s.bytesBefore - s.bytesAfter : 0
        return
            "\(s.filesCompressed.formatted()) files compressed, \(formatBytes(saved)) reclaimed, \(s.errorCount.formatted()) errors"
    }
}

private struct ActiveFilesSection: View {
    @EnvironmentObject private var live: LiveActivity

    var body: some View {
        if !live.state.activeFiles.isEmpty {
            Section("Files in progress") {
                ForEach(live.state.activeFiles) { file in
                    VStack(alignment: .leading, spacing: 3) {
                        Text(file.path).font(.caption)
                            .lineLimit(1).truncationMode(.middle)
                        ProgressView(
                            value: Double(min(file.done, file.size)),
                            total: Double(max(file.size, 1)))
                    }
                }
            }
        }
    }
}

// -- Dashboard --------------------------------------------------------------------

struct DashboardView: View {
    @EnvironmentObject private var model: AppModel

    var body: some View {
        List {
            Section("Savings over time") {
                SavingsChart()
            }
            Section("Locations") {
                if model.roots.isEmpty {
                    Text("Add a folder to get started — it stays byte-identical to every app, just smaller on disk.")
                        .foregroundStyle(.secondary)
                }
                ForEach(model.roots) { root in
                    HStack {
                        Text(root.name)
                        Text(root.path).font(.caption).foregroundStyle(.secondary)
                            .lineLimit(1).truncationMode(.middle)
                        Spacer()
                        Button("Sweep Now") { Task { await model.compress(rootId: root.id) } }
                            .disabled(model.activeJob(rootId: root.id) != nil)
                    }
                }
            }
            Section("Volumes") {
                ForEach(model.volumes) { volume in
                    VolumeRow(volume: volume)
                }
            }
            Section("Background agent") {
                HStack {
                    Circle()
                        .fill(model.connected ? Color.green : Color.red)
                        .frame(width: 8, height: 8)
                    Text(model.connected ? "Connected" : "Not connected")
                    Text("· \(model.agentServiceStatus)")
                        .foregroundStyle(.secondary)
                }
                .font(.callout)
            }
        }
        .navigationTitle("Dashboard")
        .task {
            await model.refreshVolumes()
            await model.loadHistory()
        }
    }
}

struct VolumeRow: View {
    @EnvironmentObject private var model: AppModel
    @EnvironmentObject private var live: LiveActivity
    let volume: VolumeStatus

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack {
                Text(volume.name).fontWeight(.medium)
                Text(volume.fsType).font(.caption).foregroundStyle(.secondary)
                if !volume.supportsCompression {
                    Text("no compression").font(.caption).foregroundStyle(.orange)
                }
                Spacer()
                if let activity = live.state.measuring[volume.mountPoint] {
                    ProgressView().controlSize(.small)
                    Text("Measuring… \(activity.filesSeen.formatted()) files")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .monospacedDigit()
                    Button("Cancel") {
                        Task { await model.cancelMeasure(mountPoint: volume.mountPoint) }
                    }
                } else {
                    Button("Measure Now") {
                        Task { await model.measure(mountPoint: volume.mountPoint) }
                    }
                    .disabled(!volume.supportsCompression)
                }
            }
            ProgressView(
                value: Double(volume.capacityBytes - volume.freeBytes),
                total: Double(max(volume.capacityBytes, 1)))
            HStack {
                Text(
                    "\(formatBytes(volume.capacityBytes - volume.freeBytes)) used of \(formatBytes(volume.capacityBytes))"
                )
                .font(.caption).foregroundStyle(.secondary)
                Spacer()
                if let snap = volume.latestSnapshot {
                    Text(snapshotLine(snap)).font(.caption).foregroundStyle(.secondary)
                } else {
                    Text("Not measured yet").font(.caption).foregroundStyle(.secondary)
                }
            }
        }
        .padding(.vertical, 4)
    }

    private func snapshotLine(_ snap: VolumeSnapshot) -> String {
        let percent = snap.files > 0 ? snap.compressedFiles * 100 / snap.files : 0
        var line = "compression saves \(formatBytes(snap.savedBytes)) · \(percent)% of files compressed"
        if snap.partial {
            line += " (partial)"
        }
        return line
    }
}
