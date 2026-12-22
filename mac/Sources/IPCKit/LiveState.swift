// High-frequency agent activity, kept apart from the rest of the app's state so
// that a running job only redraws the views that show it.

import Foundation

public struct ActiveFile: Identifiable, Equatable, Sendable {
    public let path: String
    public var done: UInt64
    public let size: UInt64
    public var id: String { path }
}

public struct MeasureActivity: Equatable, Sendable {
    public var jobId: UInt64
    public var filesSeen: UInt64

    public init(jobId: UInt64, filesSeen: UInt64) {
        self.jobId = jobId
        self.filesSeen = filesSeen
    }
}

public struct LiveState: Equatable, Sendable {
    static let maxActiveFiles = 32

    public private(set) var activeFiles: [ActiveFile] = []
    /// root id → files seen by the scan in flight
    public private(set) var scannedFiles: [Int64: UInt64] = [:]
    public private(set) var progress: [UInt64: JobProgress] = [:]
    /// mount point → measurement in flight
    public var measuring: [String: MeasureActivity] = [:]

    public init() {}

    public mutating func apply(_ event: AgentEvent) {
        switch event {
        case .scanProgress(let rootId, let filesSeen):
            scannedFiles[rootId] = filesSeen
        case .scanStarted(let rootId), .scanFinished(let rootId, _):
            scannedFiles.removeValue(forKey: rootId)
        case .fileStarted(_, let path, let size):
            activeFiles.append(ActiveFile(path: path, done: 0, size: size))
            if activeFiles.count > Self.maxActiveFiles {
                activeFiles.removeFirst(activeFiles.count - Self.maxActiveFiles)
            }
        case .fileProgress(_, let path, let done, _):
            if let index = activeFiles.firstIndex(where: { $0.path == path }) {
                activeFiles[index].done = done
            }
        case .fileDone(_, let path), .fileSkipped(_, let path, _):
            activeFiles.removeAll { $0.path == path }
        case .unitDone(let jobId, let latest):
            progress[jobId] = latest
        case .measureProgress(let jobId, let mountPoint, let filesSeen):
            measuring[mountPoint] = MeasureActivity(jobId: jobId, filesSeen: filesSeen)
        case .volumeSnapshotTaken(let mountPoint, _):
            measuring.removeValue(forKey: mountPoint)
        case .jobFinished(let jobId, _, _):
            activeFiles.removeAll()
            progress.removeValue(forKey: jobId)
            measuring = measuring.filter { $0.value.jobId != jobId }
        case .jobQueued, .jobStateChanged, .jobError, .unknown:
            break
        }
    }
}

extension JobProgress {
    /// Overall completion in 0...1. Migration handles every file twice:
    /// decompress, then recompress.
    public func fraction(for op: JobOp) -> Double {
        let passes: UInt64 = op == .migrate ? 2 : 1
        guard filesTotal > 0 else { return 0 }
        return min(1, Double(filesDone) / Double(filesTotal * passes))
    }
}
