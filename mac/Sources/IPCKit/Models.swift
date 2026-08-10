// Codable mirrors of the cider-ipc protocol types (design §8).
// Wire format is snake_case JSON; keys are spelled out explicitly so the two
// sides can't drift silently.

import Foundation

public let protocolVersion = 1

public enum Algorithm: String, Codable, CaseIterable, Sendable {
    case lzfse, zlib, lzvn
}

public enum Schedule: Codable, Equatable, Sendable {
    case manual
    case interval(hours: UInt32)
    case daily(hour: Int, minute: Int)
    case weekly(weekday: Int, hour: Int, minute: Int)
    /// Sweep whenever watched files change, after a quiet debounce.
    case continuous

    private enum CodingKeys: String, CodingKey {
        case kind, hours, hour, minute, weekday
    }

    public init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        switch try container.decode(String.self, forKey: .kind) {
        case "interval":
            self = .interval(hours: try container.decode(UInt32.self, forKey: .hours))
        case "daily":
            self = .daily(
                hour: try container.decode(Int.self, forKey: .hour),
                minute: try container.decode(Int.self, forKey: .minute))
        case "weekly":
            self = .weekly(
                weekday: try container.decode(Int.self, forKey: .weekday),
                hour: try container.decode(Int.self, forKey: .hour),
                minute: try container.decode(Int.self, forKey: .minute))
        case "continuous":
            self = .continuous
        default:
            self = .manual
        }
    }

    public func encode(to encoder: Encoder) throws {
        var container = encoder.container(keyedBy: CodingKeys.self)
        switch self {
        case .manual:
            try container.encode("manual", forKey: .kind)
        case .interval(let hours):
            try container.encode("interval", forKey: .kind)
            try container.encode(hours, forKey: .hours)
        case .daily(let hour, let minute):
            try container.encode("daily", forKey: .kind)
            try container.encode(hour, forKey: .hour)
            try container.encode(minute, forKey: .minute)
        case .weekly(let weekday, let hour, let minute):
            try container.encode("weekly", forKey: .kind)
            try container.encode(weekday, forKey: .weekday)
            try container.encode(hour, forKey: .hour)
            try container.encode(minute, forKey: .minute)
        case .continuous:
            try container.encode("continuous", forKey: .kind)
        }
    }
}

public enum MatchKind: String, Codable, Sendable {
    case path, glob
}

public enum RuleAction: String, Codable, Sendable {
    case include, exclude
}

public struct Rule: Codable, Equatable, Sendable {
    public var pattern: String
    public var matchKind: MatchKind
    public var action: RuleAction

    private enum CodingKeys: String, CodingKey {
        case pattern
        case matchKind = "match_kind"
        case action
    }

    public init(pattern: String, matchKind: MatchKind, action: RuleAction) {
        self.pattern = pattern
        self.matchKind = matchKind
        self.action = action
    }
}

public struct RootSettings: Codable, Equatable, Sendable {
    public var algorithm: Algorithm
    public var zlibLevel: UInt32
    public var minRatio: Double
    public var verify: Bool
    public var quietWindowSecs: UInt64
    public var schedule: Schedule

    private enum CodingKeys: String, CodingKey {
        case algorithm
        case zlibLevel = "zlib_level"
        case minRatio = "min_ratio"
        case verify
        case quietWindowSecs = "quiet_window_secs"
        case schedule
    }

    public init(
        algorithm: Algorithm = .lzfse,
        zlibLevel: UInt32 = 5,
        minRatio: Double = 0.95,
        verify: Bool = true,
        quietWindowSecs: UInt64 = 900,
        schedule: Schedule = .manual
    ) {
        self.algorithm = algorithm
        self.zlibLevel = zlibLevel
        self.minRatio = minRatio
        self.verify = verify
        self.quietWindowSecs = quietWindowSecs
        self.schedule = schedule
    }
}

public struct Root: Codable, Equatable, Identifiable, Sendable {
    public let id: Int64
    public let path: String
    public let name: String
    public var settings: RootSettings
    public var paused: Bool
    public let createdAt: Int64
    public let lastRunAt: Int64?

    private enum CodingKeys: String, CodingKey {
        case id, path, name, settings, paused
        case createdAt = "created_at"
        case lastRunAt = "last_run_at"
    }
}

public enum EntryState: String, Codable, CaseIterable, Sendable {
    case compressed, ready, wont, excluded, error

    public var label: String {
        switch self {
        case .compressed: return "Compressed"
        case .ready: return "Ready"
        case .wont: return "Won't compress"
        case .excluded: return "Excluded"
        case .error: return "Error"
        }
    }
}

public struct Entry: Codable, Equatable, Identifiable, Sendable {
    public let relPath: String
    public let isDir: Bool
    public let size: UInt64
    public let onDiskSize: UInt64
    public let mtimeNs: Int64
    public let state: EntryState
    public let reason: String?

    public var id: String { relPath }

    private enum CodingKeys: String, CodingKey {
        case relPath = "rel_path"
        case isDir = "is_dir"
        case size
        case onDiskSize = "on_disk_size"
        case mtimeNs = "mtime_ns"
        case state, reason
    }
}

public struct RootStats: Codable, Equatable, Sendable {
    public let files: UInt64
    public let compressedFiles: UInt64
    public let readyFiles: UInt64
    public let wontFiles: UInt64
    public let excludedFiles: UInt64
    public let errorFiles: UInt64
    public let logicalBytes: UInt64
    public let physicalBytes: UInt64

    private enum CodingKeys: String, CodingKey {
        case files
        case compressedFiles = "compressed_files"
        case readyFiles = "ready_files"
        case wontFiles = "wont_files"
        case excludedFiles = "excluded_files"
        case errorFiles = "error_files"
        case logicalBytes = "logical_bytes"
        case physicalBytes = "physical_bytes"
    }

    public var savedBytes: UInt64 { logicalBytes >= physicalBytes ? logicalBytes - physicalBytes : 0 }
}

public enum JobOp: String, Codable, Sendable {
    case compress, decompress, migrate, measure
}

public enum JobState: String, Codable, Sendable {
    case queued, running, paused, cancelled, finished, failed
}

public enum JobTrigger: String, Codable, Sendable {
    case manual, schedule
}

public struct JobInfo: Codable, Equatable, Identifiable, Sendable {
    public let id: UInt64
    public let rootId: Int64?
    public let op: JobOp
    public let trigger: JobTrigger
    public var state: JobState

    private enum CodingKeys: String, CodingKey {
        case id
        case rootId = "root_id"
        case op, trigger, state
    }
}

public struct JobProgress: Codable, Equatable, Sendable {
    public let filesDone: UInt64
    public let filesTotal: UInt64
    public let bytesDone: UInt64
    public let bytesTotal: UInt64

    private enum CodingKeys: String, CodingKey {
        case filesDone = "files_done"
        case filesTotal = "files_total"
        case bytesDone = "bytes_done"
        case bytesTotal = "bytes_total"
    }
}

public struct RunSummary: Codable, Equatable, Sendable {
    public let runId: Int64
    public let filesSeen: UInt64
    public let filesCompressed: UInt64
    public let filesSkipped: UInt64
    public let bytesLogical: UInt64
    public let bytesBefore: UInt64
    public let bytesAfter: UInt64
    public let errorCount: UInt64

    private enum CodingKeys: String, CodingKey {
        case runId = "run_id"
        case filesSeen = "files_seen"
        case filesCompressed = "files_compressed"
        case filesSkipped = "files_skipped"
        case bytesLogical = "bytes_logical"
        case bytesBefore = "bytes_before"
        case bytesAfter = "bytes_after"
        case errorCount = "error_count"
    }
}

public struct DirUsage: Codable, Equatable, Sendable {
    public let path: String
    public let uncompressedBytes: UInt64

    private enum CodingKeys: String, CodingKey {
        case path
        case uncompressedBytes = "uncompressed_bytes"
    }
}

public struct VolumeSnapshot: Codable, Equatable, Sendable {
    public let takenAt: Int64
    public let files: UInt64
    public let compressedFiles: UInt64
    public let logicalBytes: UInt64
    public let physicalBytes: UInt64
    public let freeBytes: UInt64
    public let partial: Bool
    public let skippedDirs: UInt64
    public let topUncompressed: [DirUsage]

    private enum CodingKeys: String, CodingKey {
        case takenAt = "taken_at"
        case files
        case compressedFiles = "compressed_files"
        case logicalBytes = "logical_bytes"
        case physicalBytes = "physical_bytes"
        case freeBytes = "free_bytes"
        case partial
        case skippedDirs = "skipped_dirs"
        case topUncompressed = "top_uncompressed"
    }

    public var savedBytes: UInt64 { logicalBytes >= physicalBytes ? logicalBytes - physicalBytes : 0 }
}

public struct VolumeStatus: Codable, Equatable, Identifiable, Sendable {
    public let mountPoint: String
    public let name: String
    public let fsType: String
    public let supportsCompression: Bool
    public let capacityBytes: UInt64
    public let freeBytes: UInt64
    public let latestSnapshot: VolumeSnapshot?

    public var id: String { mountPoint }

    private enum CodingKeys: String, CodingKey {
        case mountPoint = "mount_point"
        case name
        case fsType = "fs_type"
        case supportsCompression = "supports_compression"
        case capacityBytes = "capacity_bytes"
        case freeBytes = "free_bytes"
        case latestSnapshot = "latest_snapshot"
    }
}

public struct SystemStatus: Codable, Equatable, Sendable {
    public let agentVersion: String
    public let protocolVersion: UInt32
    public let onAcPower: Bool
    public let jobs: [JobInfo]

    private enum CodingKeys: String, CodingKey {
        case agentVersion = "agent_version"
        case protocolVersion = "protocol_version"
        case onAcPower = "on_ac_power"
        case jobs
    }
}

public struct Hello: Codable, Equatable, Sendable {
    public let agentVersion: String
    public let protocolVersion: UInt32

    private enum CodingKeys: String, CodingKey {
        case agentVersion = "agent_version"
        case protocolVersion = "protocol_version"
    }
}

public struct RunRecord: Codable, Equatable, Identifiable, Sendable {
    public let id: Int64
    public let rootId: Int64?
    public let trigger: String
    public let startedAt: Int64
    public let finishedAt: Int64?
    public let status: String
    public let filesSeen: UInt64
    public let filesCompressed: UInt64
    public let filesSkipped: UInt64
    public let bytesLogical: UInt64
    public let bytesBefore: UInt64
    public let bytesAfter: UInt64
    public let errorCount: UInt64

    private enum CodingKeys: String, CodingKey {
        case id
        case rootId = "root_id"
        case trigger
        case startedAt = "started_at"
        case finishedAt = "finished_at"
        case status
        case filesSeen = "files_seen"
        case filesCompressed = "files_compressed"
        case filesSkipped = "files_skipped"
        case bytesLogical = "bytes_logical"
        case bytesBefore = "bytes_before"
        case bytesAfter = "bytes_after"
        case errorCount = "error_count"
    }

    public var savedBytes: UInt64 {
        bytesBefore >= bytesAfter ? bytesBefore - bytesAfter : 0
    }
}

public struct SnapshotRecord: Codable, Equatable, Sendable {
    public let rootId: Int64
    public let takenAt: Int64
    public let logicalBytes: UInt64
    public let physicalBytes: UInt64

    private enum CodingKeys: String, CodingKey {
        case rootId = "root_id"
        case takenAt = "taken_at"
        case logicalBytes = "logical_bytes"
        case physicalBytes = "physical_bytes"
    }

    public var savedBytes: UInt64 {
        logicalBytes >= physicalBytes ? logicalBytes - physicalBytes : 0
    }
}

public struct RunErrorRecord: Codable, Equatable, Identifiable, Sendable {
    public let path: String
    public let message: String
    public var id: String { path + message }
}

public struct CatalogQueryResult: Codable, Equatable, Sendable {
    public let entries: [Entry]
    public let nextCursor: String?
    public let stats: RootStats

    private enum CodingKeys: String, CodingKey {
        case entries
        case nextCursor = "next_cursor"
        case stats
    }
}
