// Server-push events, internally tagged with "type" (mirrors cider-ipc Event).

import Foundation

public enum AgentEvent: Equatable, Sendable {
    case scanStarted(rootId: Int64)
    case scanProgress(rootId: Int64, filesSeen: UInt64)
    case scanFinished(rootId: Int64, stats: RootStats)
    case jobQueued(job: JobInfo)
    case jobStateChanged(jobId: UInt64, state: JobState)
    case fileStarted(jobId: UInt64, path: String, size: UInt64)
    case fileProgress(jobId: UInt64, path: String, done: UInt64, size: UInt64)
    case fileDone(jobId: UInt64, path: String)
    case fileSkipped(jobId: UInt64, path: String, reason: String)
    case jobError(jobId: UInt64, path: String?, message: String)
    case unitDone(jobId: UInt64, progress: JobProgress)
    case jobFinished(jobId: UInt64, state: JobState, summary: RunSummary)
    case measureProgress(jobId: UInt64, mountPoint: String, filesSeen: UInt64)
    case volumeSnapshotTaken(mountPoint: String, snapshot: VolumeSnapshot)
    case unknown(type: String)
}

extension AgentEvent: Decodable {
    private enum CodingKeys: String, CodingKey {
        case type
        case rootId = "root_id"
        case filesSeen = "files_seen"
        case stats, job, state, path, size, done, reason, message, progress, summary, snapshot
        case jobId = "job_id"
        case mountPoint = "mount_point"
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        switch try c.decode(String.self, forKey: .type) {
        case "scan_started":
            self = .scanStarted(rootId: try c.decode(Int64.self, forKey: .rootId))
        case "scan_progress":
            self = .scanProgress(
                rootId: try c.decode(Int64.self, forKey: .rootId),
                filesSeen: try c.decode(UInt64.self, forKey: .filesSeen))
        case "scan_finished":
            self = .scanFinished(
                rootId: try c.decode(Int64.self, forKey: .rootId),
                stats: try c.decode(RootStats.self, forKey: .stats))
        case "job_queued":
            self = .jobQueued(job: try c.decode(JobInfo.self, forKey: .job))
        case "job_state_changed":
            self = .jobStateChanged(
                jobId: try c.decode(UInt64.self, forKey: .jobId),
                state: try c.decode(JobState.self, forKey: .state))
        case "file_started":
            self = .fileStarted(
                jobId: try c.decode(UInt64.self, forKey: .jobId),
                path: try c.decode(String.self, forKey: .path),
                size: try c.decode(UInt64.self, forKey: .size))
        case "file_progress":
            self = .fileProgress(
                jobId: try c.decode(UInt64.self, forKey: .jobId),
                path: try c.decode(String.self, forKey: .path),
                done: try c.decode(UInt64.self, forKey: .done),
                size: try c.decode(UInt64.self, forKey: .size))
        case "file_done":
            self = .fileDone(
                jobId: try c.decode(UInt64.self, forKey: .jobId),
                path: try c.decode(String.self, forKey: .path))
        case "file_skipped":
            self = .fileSkipped(
                jobId: try c.decode(UInt64.self, forKey: .jobId),
                path: try c.decode(String.self, forKey: .path),
                reason: try c.decode(String.self, forKey: .reason))
        case "job_error":
            self = .jobError(
                jobId: try c.decode(UInt64.self, forKey: .jobId),
                path: try c.decodeIfPresent(String.self, forKey: .path),
                message: try c.decode(String.self, forKey: .message))
        case "unit_done":
            self = .unitDone(
                jobId: try c.decode(UInt64.self, forKey: .jobId),
                progress: try c.decode(JobProgress.self, forKey: .progress))
        case "job_finished":
            self = .jobFinished(
                jobId: try c.decode(UInt64.self, forKey: .jobId),
                state: try c.decode(JobState.self, forKey: .state),
                summary: try c.decode(RunSummary.self, forKey: .summary))
        case "measure_progress":
            self = .measureProgress(
                jobId: try c.decode(UInt64.self, forKey: .jobId),
                mountPoint: try c.decode(String.self, forKey: .mountPoint),
                filesSeen: try c.decode(UInt64.self, forKey: .filesSeen))
        case "volume_snapshot_taken":
            self = .volumeSnapshotTaken(
                mountPoint: try c.decode(String.self, forKey: .mountPoint),
                snapshot: try c.decode(VolumeSnapshot.self, forKey: .snapshot))
        case let other:
            self = .unknown(type: other)
        }
    }
}
