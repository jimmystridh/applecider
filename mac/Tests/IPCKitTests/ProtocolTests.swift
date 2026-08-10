import XCTest

@testable import IPCKit

final class ProtocolTests: XCTestCase {
    func testDecodeRootFromWireFormat() throws {
        let json = """
            {"id": 3, "path": "/Users/x/Dev", "name": "Dev",
             "settings": {"algorithm": "lzfse", "zlib_level": 5, "min_ratio": 0.95,
                          "verify": true, "quiet_window_secs": 900,
                          "schedule": {"kind": "daily", "hour": 3, "minute": 0}},
             "paused": false, "created_at": 1754000000, "last_run_at": null}
            """
        let root = try JSONDecoder().decode(Root.self, from: Data(json.utf8))
        XCTAssertEqual(root.id, 3)
        XCTAssertEqual(root.settings.algorithm, .lzfse)
        XCTAssertEqual(root.settings.schedule, .daily(hour: 3, minute: 0))
        XCTAssertNil(root.lastRunAt)
    }

    func testSettingsEncodesSnakeCase() throws {
        let data = try JSONEncoder().encode(RootSettings())
        let object = try XCTUnwrap(JSONSerialization.jsonObject(with: data) as? [String: Any])
        XCTAssertEqual(object["min_ratio"] as? Double, 0.95)
        XCTAssertEqual(object["quiet_window_secs"] as? UInt64, 900)
        let schedule = try XCTUnwrap(object["schedule"] as? [String: Any])
        XCTAssertEqual(schedule["kind"] as? String, "manual")
    }

    func testDecodeTaggedEvent() throws {
        let json = """
            {"type": "file_skipped", "job_id": 7, "path": "/tmp/x",
             "reason": "Other hard links exist to file"}
            """
        let event = try JSONDecoder().decode(AgentEvent.self, from: Data(json.utf8))
        XCTAssertEqual(
            event, .fileSkipped(jobId: 7, path: "/tmp/x", reason: "Other hard links exist to file"))
    }

    func testDecodeMeasureProgressEvent() throws {
        let json = #"{"type": "measure_progress", "job_id": 4, "mount_point": "/", "files_seen": 120000}"#
        let event = try JSONDecoder().decode(AgentEvent.self, from: Data(json.utf8))
        XCTAssertEqual(event, .measureProgress(jobId: 4, mountPoint: "/", filesSeen: 120_000))
    }

    func testCoalesceDropsIntraBatchFileNoise() {
        var events: [AgentEvent] = []
        // A file whose whole lifetime is inside the batch: fully dropped.
        events.append(.fileStarted(jobId: 1, path: "/a", size: 100))
        events.append(.fileProgress(jobId: 1, path: "/a", done: 50, size: 100))
        events.append(.fileDone(jobId: 1, path: "/a"))
        // A file still in flight: started survives, only latest progress kept.
        events.append(.fileStarted(jobId: 1, path: "/b", size: 100))
        events.append(.fileProgress(jobId: 1, path: "/b", done: 10, size: 100))
        events.append(.fileProgress(jobId: 1, path: "/b", done: 60, size: 100))
        // Job-level events always survive.
        events.append(.jobStateChanged(jobId: 1, state: .running))
        events.append(contentsOf: Array(repeating: .scanProgress(rootId: 1, filesSeen: 5), count: 3))

        let coalesced = AgentClient.coalesce(events)
        XCTAssertFalse(coalesced.contains { if case .fileStarted(_, "/a", _) = $0 { true } else { false } })
        XCTAssertFalse(coalesced.contains { if case .fileDone(_, "/a") = $0 { true } else { false } })
        XCTAssertTrue(coalesced.contains { if case .fileStarted(_, "/b", _) = $0 { true } else { false } })
        XCTAssertFalse(
            coalesced.contains { if case .fileProgress(_, "/b", 10, _) = $0 { true } else { false } })
        XCTAssertTrue(
            coalesced.contains { if case .fileProgress(_, "/b", 60, _) = $0 { true } else { false } })
        XCTAssertTrue(coalesced.contains { if case .jobStateChanged = $0 { true } else { false } })
    }

    func testCoalesceLeavesSmallBatchesAlone() {
        let events: [AgentEvent] = [
            .fileStarted(jobId: 1, path: "/a", size: 10),
            .fileDone(jobId: 1, path: "/a"),
        ]
        XCTAssertEqual(AgentClient.coalesce(events), events)
    }

    func testUnknownEventTypeIsTolerated() throws {
        let json = #"{"type": "brand_new_event", "whatever": 1}"#
        let event = try JSONDecoder().decode(AgentEvent.self, from: Data(json.utf8))
        XCTAssertEqual(event, .unknown(type: "brand_new_event"))
    }

    func testDecodeJobFinishedEvent() throws {
        let json = """
            {"type": "job_finished", "job_id": 2, "state": "finished",
             "summary": {"run_id": 1, "files_seen": 10, "files_compressed": 8,
                         "files_skipped": 2, "bytes_logical": 1000, "bytes_before": 1000,
                         "bytes_after": 400, "error_count": 0}}
            """
        let event = try JSONDecoder().decode(AgentEvent.self, from: Data(json.utf8))
        guard case .jobFinished(let jobId, let state, let summary) = event else {
            return XCTFail("wrong case: \(event)")
        }
        XCTAssertEqual(jobId, 2)
        XCTAssertEqual(state, .finished)
        XCTAssertEqual(summary.filesCompressed, 8)
    }
}
