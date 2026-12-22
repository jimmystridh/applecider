import Charts
import IPCKit
import SwiftUI

struct HistoryView: View {
    @EnvironmentObject private var model: AppModel
    @State private var expandedRun: Int64?

    var body: some View {
        List {
            if model.runs.isEmpty {
                Text("No runs yet — sweeps and migrations will show up here.")
                    .foregroundStyle(.secondary)
            }
            ForEach(model.runs) { run in
                VStack(alignment: .leading, spacing: 4) {
                    HStack {
                        Text(rootName(run.rootId)).fontWeight(.medium)
                        Text(run.trigger).font(.caption).foregroundStyle(.secondary)
                        StatusBadge(status: run.status)
                        Spacer()
                        Text(dateString(run.startedAt))
                            .font(.caption).foregroundStyle(.secondary).monospacedDigit()
                    }
                    HStack(spacing: 14) {
                        Text("\(run.filesCompressed.formatted()) compressed")
                        Text("\(run.filesSkipped.formatted()) skipped")
                        Text("saved \(formatBytes(run.savedBytes))")
                        if run.errorCount > 0 {
                            Button("\(run.errorCount) errors") {
                                expandedRun = expandedRun == run.id ? nil : run.id
                                if expandedRun == run.id {
                                    Task { await model.loadErrors(runId: run.id) }
                                }
                            }
                            .buttonStyle(.link)
                            .foregroundStyle(.red)
                        }
                    }
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .monospacedDigit()

                    if expandedRun == run.id {
                        ForEach(model.runErrors[run.id] ?? []) { error in
                            Text("\(error.path): \(error.message)")
                                .font(.caption2)
                                .foregroundStyle(.red)
                                .lineLimit(2)
                        }
                    }
                }
                .padding(.vertical, 2)
            }
        }
        .navigationTitle("History")
        .task { await model.loadHistory() }
        .refreshable { await model.loadHistory() }
    }

    private func rootName(_ rootId: Int64?) -> String {
        rootId.flatMap { id in model.roots.first { $0.id == id }?.name } ?? "(removed)"
    }
}

struct StatusBadge: View {
    let status: String

    var body: some View {
        Text(status)
            .font(.caption2)
            .padding(.horizontal, 6)
            .padding(.vertical, 1)
            .background(color.opacity(0.15), in: Capsule())
            .foregroundStyle(color)
    }

    private var color: Color {
        switch status {
        case "finished": return .green
        case "cancelled", "interrupted": return .orange
        case "running": return .blue
        default: return .red
        }
    }
}

/// Savings over time (design §7 Dashboard): one line per location, from the
/// snapshots recorded after every run.
struct SavingsChart: View {
    @EnvironmentObject private var model: AppModel

    /// Beyond this many points, markers merge into a smear over the line.
    private static let maxMarkedPoints = 60

    private struct Point: Identifiable {
        let id: Int
        let date: Date
        let savedGB: Double
        let root: String
    }

    private var points: [Point] {
        let names = Dictionary(uniqueKeysWithValues: model.roots.map { ($0.id, $0.name) })
        return model.snapshots.reversed().enumerated().compactMap { index, snap in
            guard let name = names[snap.rootId] else { return nil }
            return Point(
                id: index,
                date: Date(timeIntervalSince1970: TimeInterval(snap.takenAt)),
                savedGB: Double(snap.savedBytes) / 1_000_000_000,
                root: name)
        }
    }

    var body: some View {
        let data = points
        if data.count >= 2 {
            Chart(data) { point in
                LineMark(
                    x: .value("Time", point.date),
                    y: .value("Saved (GB)", point.savedGB)
                )
                .foregroundStyle(by: .value("Location", point.root))
                if data.count <= Self.maxMarkedPoints {
                    PointMark(
                        x: .value("Time", point.date),
                        y: .value("Saved (GB)", point.savedGB)
                    )
                    .foregroundStyle(by: .value("Location", point.root))
                }
            }
            .chartYAxisLabel("GB saved")
            .frame(height: 180)
            .padding(.vertical, 4)
        } else {
            Text("Savings over time appears here after a couple of sweeps.")
                .font(.caption)
                .foregroundStyle(.secondary)
        }
    }
}

func dateString(_ epoch: Int64) -> String {
    let date = Date(timeIntervalSince1970: TimeInterval(epoch))
    return date.formatted(date: .abbreviated, time: .shortened)
}
