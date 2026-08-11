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

    var body: some View {
        NavigationSplitView {
            List(selection: $selection) {
                Section("Overview") {
                    Label("Dashboard", systemImage: "gauge")
                        .tag(SidebarSelection.dashboard)
                    Label("Activity", systemImage: "clock.arrow.circlepath")
                        .badge(model.jobs.filter { $0.state == .running || $0.state == .queued }.count)
                        .tag(SidebarSelection.activity) // tag must be outermost or List selection ignores the row
                    Label("History", systemImage: "list.bullet.rectangle")
                        .tag(SidebarSelection.history)
                }
                Section("Locations") {
                    ForEach(model.roots) { root in
                        VStack(alignment: .leading, spacing: 3) {
                            Text(root.name).fontWeight(.medium)
                            if model.scanningRoots.contains(root.id) {
                                Text("Scanning…").font(.caption).foregroundStyle(.secondary)
                            } else if let stats = model.statsByRoot[root.id], stats.files > 0 {
                                ProgressView(
                                    value: Double(stats.compressedFiles),
                                    total: Double(stats.files)
                                )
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
                        .tag(SidebarSelection.root(root.id))
                        .contextMenu {
                            Button("Compress Now") { Task { await model.compress(rootId: root.id) } }
                            Button("Rescan") { Task { await model.rescan(rootId: root.id) } }
                            Divider()
                            Button("Remove Location", role: .destructive) {
                                Task { await model.removeLocation(id: root.id) }
                            }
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
                ContentUnavailableCompat(
                    title: "Agent not running",
                    message:
                        "The background agent could not be started. Outside the app bundle, start it with `cargo run -p ciderd`.\n\(error)")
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
                try await model.addLocation(path: url.path)
                selection = .root(model.roots.last?.id ?? 0)
            } catch {
                let alert = NSAlert()
                alert.messageText = "Can't manage this folder"
                alert.informativeText = "\(error)"
                alert.runModal()
            }
        }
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

    /// Above this many candidate files, warn about rewrite/backup cost first.
    private static let largeSweepThreshold: UInt64 = 10_000

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            header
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
            Button {
                showingSettings = true
            } label: {
                Label("Settings…", systemImage: "gearshape")
            }
            .help("Schedule and compression settings for this location")
            Menu {
                Button("Decompress…") { Task { await model.decompress(rootId: root.id) } }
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
        .alert("Migrate compressed files?", isPresented: $confirmingMigrate) {
            Button("Migrate") { Task { await model.migrate(rootId: root.id) } }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text(
                "Every compressed file is decompressed and re-compressed with \(root.settings.algorithm.rawValue.uppercased()), one batch at a time. Free disk space is checked before each batch."
            )
        }
        .navigationTitle(root.name)
    }

    private var footer: some View {
        HStack(spacing: 16) {
            Text(
                "Schedule: \(scheduleDescription(root.settings.schedule)) · \(root.settings.algorithm.rawValue.uppercased()) · verify \(root.settings.verify ? "on" : "off")"
            )
            Spacer()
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
                    Text("\(stats.files) files").font(.caption).foregroundStyle(.secondary)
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
            get: { model.stateFilter },
            set: { newValue in
                model.stateFilter = newValue
                Task { await model.loadEntries() }
            })
    }

    private var table: some View {
        Table(model.entries) {
            TableColumn("") { entry in
                Toggle("", isOn: includeBinding(entry))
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
                }
            }
            TableColumn("Status") { entry in
                if entry.isDir {
                    if entry.state == .excluded {
                        StatusChip(state: .excluded, reason: nil)
                    }
                } else {
                    StatusChip(state: entry.state, reason: entry.reason)
                }
            }
            .width(140)
            TableColumn("Size") { entry in
                if !entry.isDir {
                    Text(formatBytes(entry.size)).monospacedDigit()
                }
            }
            .width(90)
            TableColumn("On disk") { entry in
                if !entry.isDir {
                    Text(formatBytes(entry.onDiskSize)).monospacedDigit()
                }
            }
            .width(90)
            TableColumn("Saved") { entry in
                if !entry.isDir {
                    Text(savedPercent(entry)).monospacedDigit()
                }
            }
            .width(60)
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
        case .wont, .excluded: return .secondary.opacity(0.8) == .secondary ? .gray : .gray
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
        List {
            Section("Jobs") {
                if model.jobs.isEmpty {
                    Text("No jobs yet.").foregroundStyle(.secondary)
                }
                ForEach(model.jobs.reversed()) { job in
                    HStack {
                        Text("#\(job.id) \(job.op.rawValue)")
                        if let rootId = job.rootId,
                            let root = model.roots.first(where: { $0.id == rootId })
                        {
                            Text(root.name).foregroundStyle(.secondary)
                        }
                        Spacer()
                        Text(job.state.rawValue).font(.caption).textCase(.uppercase)
                            .foregroundStyle(.secondary)
                        if job.state == .running {
                            Button("Pause") { Task { try? await model.client.pauseJob(id: job.id) } }
                            Button("Cancel") { Task { try? await model.client.cancelJob(id: job.id) } }
                        } else if job.state == .paused {
                            Button("Resume") { Task { try? await model.client.resumeJob(id: job.id) } }
                            Button("Cancel") { Task { try? await model.client.cancelJob(id: job.id) } }
                        }
                    }
                }
            }
            if !model.activeFiles.isEmpty {
                Section("Compressing now") {
                    ForEach(model.activeFiles) { file in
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
            if let finished = model.lastFinished {
                Section("Last run") {
                    Text(summaryLine(finished))
                }
            }
        }
        .navigationTitle("Activity")
        .task { await model.refreshJobs() }
    }

    private func summaryLine(
        _ finished: (job: UInt64, state: JobState, summary: RunSummary)
    ) -> String {
        let s = finished.summary
        let saved = s.bytesBefore >= s.bytesAfter ? s.bytesBefore - s.bytesAfter : 0
        return
            "Job #\(finished.job) \(finished.state.rawValue): \(s.filesCompressed) files compressed, \(formatBytes(saved)) reclaimed, \(s.errorCount) errors"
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
                    }
                }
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
                if let activity = model.measuring[volume.mountPoint] {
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
