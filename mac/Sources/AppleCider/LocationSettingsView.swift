import IPCKit
import SwiftUI

/// Per-location settings: schedule (the recurring sweep), algorithm, safety.
/// Writes back through roots.update; the resident agent picks the schedule up
/// on its next tick.
struct LocationSettingsView: View {
    @EnvironmentObject private var model: AppModel
    @Environment(\.dismiss) private var dismiss
    let root: Root

    private enum ScheduleKind: String, CaseIterable, Identifiable {
        case manual = "Manual only"
        case interval = "Every N hours"
        case daily = "Daily at…"
        case continuous = "When files change"
        var id: String { rawValue }
    }

    /// Shipped exclusion presets — patterns mirror the engine's
    /// `rules::preset_rules` (and the built-in cloud protections are separate
    /// and always on).
    static let presets: [(key: String, label: String, patterns: [String])] = [
        (
            "media", "Skip already-compressed media & archives",
            [
                "*.mp4", "*.m4v", "*.mov", "*.heic", "*.jpg", "*.jpeg", "*.png", "*.gif",
                "*.zip", "*.gz", "*.xz", "*.zst", "*.bz2", "*.7z", "*.dmg", "*.aar", "*.jar",
            ]
        ),
        (
            "developer", "Skip developer churn (node_modules, target, .git)",
            ["**/node_modules/**", "**/target/**", "**/.git/objects/**"]
        ),
        (
            "vm", "Skip VM & disk images",
            ["*.sparsebundle", "*.sparseimage", "*.vmdk", "*.qcow2", "*.vdi"]
        ),
    ]

    @State private var scheduleKind: ScheduleKind = .manual
    @State private var intervalHours: Int = 6
    @State private var dailyTime = DateComponents(hour: 3, minute: 0)
    @State private var algorithm: Algorithm = .lzfse
    @State private var zlibLevel: Double = 5
    @State private var verify = true
    @State private var quietMinutes: Int = 15
    @State private var enabledPresets: Set<String> = []
    @State private var saveError: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            Form {
                Section("Recurring sweep") {
                    Picker("Schedule", selection: $scheduleKind) {
                        ForEach(ScheduleKind.allCases) { kind in
                            Text(kind.rawValue).tag(kind)
                        }
                    }
                    switch scheduleKind {
                    case .manual:
                        Text("Compression runs only when you press Compress Now.")
                            .font(.caption).foregroundStyle(.secondary)
                    case .interval:
                        Stepper(value: $intervalHours, in: 1...168) {
                            Text("Every \(intervalHours) hour\(intervalHours == 1 ? "" : "s")")
                        }
                    case .daily:
                        HStack {
                            Stepper(value: hourBinding, in: 0...23) {
                                Text("Hour: \(dailyTime.hour ?? 0, specifier: "%02d")")
                            }
                            Stepper(value: minuteBinding, in: 0...59, step: 5) {
                                Text("Minute: \(dailyTime.minute ?? 0, specifier: "%02d")")
                            }
                        }
                    case .continuous:
                        Text(
                            "The agent watches this folder and sweeps ~5 minutes after changes stop. Only changed subfolders are rescanned."
                        )
                        .font(.caption).foregroundStyle(.secondary)
                    }
                    Text(
                        "Scheduled sweeps run in the background agent — the app window can stay closed. Sweeps wait for AC power and skip files modified in the last \(quietMinutes) minutes."
                    )
                    .font(.caption).foregroundStyle(.secondary)
                }

                Section("Compression") {
                    Picker("Algorithm", selection: $algorithm) {
                        Text("LZFSE (recommended)").tag(Algorithm.lzfse)
                        Text("ZLIB").tag(Algorithm.zlib)
                        Text("LZVN").tag(Algorithm.lzvn)
                    }
                    if algorithm == .zlib {
                        Slider(value: $zlibLevel, in: 1...12, step: 1) {
                            Text("Level: \(Int(zlibLevel))")
                        }
                    }
                    Toggle("Verify contents before replacing files", isOn: $verify)
                    Stepper(value: $quietMinutes, in: 0...240, step: 5) {
                        Text("Quiet window: \(quietMinutes) min")
                    }
                }

                Section("Exclusion presets") {
                    ForEach(Self.presets, id: \.key) { preset in
                        Toggle(preset.label, isOn: presetBinding(preset.key))
                    }
                    Text(
                        "Cloud-synced folders (iCloud Drive, Google Drive, Dropbox), Trash, and photo libraries are always excluded."
                    )
                    .font(.caption).foregroundStyle(.secondary)
                }
            }
            .formStyle(.grouped)

            if let saveError {
                Text(saveError).foregroundStyle(.red).font(.caption).padding(.horizontal)
            }
            HStack {
                Spacer()
                Button("Cancel") { dismiss() }
                    .keyboardShortcut(.cancelAction)
                Button("Save") { save() }
                    .keyboardShortcut(.defaultAction)
            }
            .padding()
        }
        .frame(width: 460, height: 480)
        .onAppear(perform: load)
    }

    private var hourBinding: Binding<Int> {
        Binding(get: { dailyTime.hour ?? 0 }, set: { dailyTime.hour = $0 })
    }

    private var minuteBinding: Binding<Int> {
        Binding(get: { dailyTime.minute ?? 0 }, set: { dailyTime.minute = $0 })
    }

    private func presetBinding(_ key: String) -> Binding<Bool> {
        Binding(
            get: { enabledPresets.contains(key) },
            set: { on in
                if on {
                    enabledPresets.insert(key)
                } else {
                    enabledPresets.remove(key)
                }
            })
    }

    private func load() {
        let settings = root.settings
        algorithm = settings.algorithm
        zlibLevel = Double(settings.zlibLevel)
        verify = settings.verify
        quietMinutes = Int(settings.quietWindowSecs / 60)
        switch settings.schedule {
        case .manual:
            scheduleKind = .manual
        case .interval(let hours):
            scheduleKind = .interval
            intervalHours = Int(hours)
        case .daily(let hour, let minute):
            scheduleKind = .daily
            dailyTime = DateComponents(hour: hour, minute: minute)
        case .weekly(_, let hour, let minute):
            scheduleKind = .daily // weekly not exposed in v1 UI; degrade gracefully
            dailyTime = DateComponents(hour: hour, minute: minute)
        case .continuous:
            scheduleKind = .continuous
        }

        Task {
            await model.loadRules(rootId: root.id)
            let rules = model.rulesByRoot[root.id] ?? []
            let globExcludes = Set(
                rules.filter { $0.matchKind == .glob && $0.action == .exclude }
                    .map(\.pattern))
            enabledPresets = Set(
                Self.presets
                    .filter { preset in preset.patterns.allSatisfy(globExcludes.contains) }
                    .map(\.key))
        }
    }

    private func save() {
        let schedule: Schedule
        switch scheduleKind {
        case .manual:
            schedule = .manual
        case .interval:
            schedule = .interval(hours: UInt32(intervalHours))
        case .daily:
            schedule = .daily(hour: dailyTime.hour ?? 3, minute: dailyTime.minute ?? 0)
        case .continuous:
            schedule = .continuous
        }
        let settings = RootSettings(
            algorithm: algorithm,
            zlibLevel: UInt32(zlibLevel),
            minRatio: root.settings.minRatio,
            verify: verify,
            quietWindowSecs: UInt64(quietMinutes * 60),
            schedule: schedule
        )

        // Rebuild rules: user rules minus every known preset pattern, plus
        // the currently enabled presets.
        let allPresetPatterns = Set(Self.presets.flatMap(\.patterns))
        var rules = (model.rulesByRoot[root.id] ?? []).filter { rule in
            !(rule.matchKind == .glob && allPresetPatterns.contains(rule.pattern))
        }
        for preset in Self.presets where enabledPresets.contains(preset.key) {
            rules.append(
                contentsOf: preset.patterns.map {
                    Rule(pattern: $0, matchKind: .glob, action: .exclude)
                })
        }

        Task {
            do {
                try await model.setRules(rootId: root.id, rules: rules)
                try await model.updateSettings(rootId: root.id, settings: settings)
                dismiss()
            } catch {
                saveError = "\(error)"
            }
        }
    }
}

func scheduleDescription(_ schedule: Schedule) -> String {
    switch schedule {
    case .manual:
        return "manual"
    case .interval(let hours):
        return "every \(hours)h"
    case .daily(let hour, let minute):
        return String(format: "daily %02d:%02d", hour, minute)
    case .weekly(let weekday, let hour, let minute):
        let days = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"]
        let day = days.indices.contains(weekday) ? days[weekday] : "?"
        return String(format: "weekly %@ %02d:%02d", day, hour, minute)
    case .continuous:
        return "when files change"
    }
}
