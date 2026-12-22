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

    func testIncomingMessagesAreRouted() throws {
        func decode(_ json: String) throws -> IncomingMessage {
            try JSONDecoder().decode(IncomingMessage.self, from: Data(json.utf8))
        }
        guard case .response(7, nil) = try decode(#"{"jsonrpc":"2.0","id":7,"result":[1]}"#) else {
            return XCTFail("success response")
        }
        guard
            case .response(8, let error?) = try decode(
                #"{"jsonrpc":"2.0","id":8,"error":{"code":-3,"message":"no"}}"#)
        else { return XCTFail("error response") }
        XCTAssertEqual(error.code, -3)
        XCTAssertEqual(error.message, "no")
        guard
            case .event(.scanStarted(rootId: 2)) = try decode(
                #"{"jsonrpc":"2.0","method":"event","params":{"type":"scan_started","root_id":2}}"#)
        else { return XCTFail("event") }
    }

    func testLiveStateTracksAJobFromStartToFinish() {
        var live = LiveState()
        live.apply(.scanProgress(rootId: 1, filesSeen: 5000))
        XCTAssertEqual(live.scannedFiles, [1: 5000])
        live.apply(.fileStarted(jobId: 9, path: "/a", size: 100))
        live.apply(.fileProgress(jobId: 9, path: "/a", done: 60, size: 100))
        XCTAssertEqual(live.activeFiles.map(\.done), [60])

        let halfway = JobProgress(filesDone: 50, filesTotal: 100, bytesDone: 1, bytesTotal: 2)
        live.apply(.unitDone(jobId: 9, progress: halfway))
        XCTAssertEqual(live.progress[9]?.fraction(for: .compress), 0.5)
        XCTAssertEqual(live.progress[9]?.fraction(for: .migrate), 0.25)

        live.measuring["/"] = MeasureActivity(jobId: 10, filesSeen: 1)
        let summary = RunSummary(
            runId: 1, filesSeen: 0, filesCompressed: 0, filesSkipped: 0, bytesLogical: 0,
            bytesBefore: 0, bytesAfter: 0, errorCount: 0)
        live.apply(.jobFinished(jobId: 9, state: .finished, summary: summary))
        XCTAssertTrue(live.activeFiles.isEmpty)
        XCTAssertTrue(live.progress.isEmpty)
        XCTAssertEqual(live.measuring.count, 1, "another job's measurement continues")
    }

    func testLiveStateCapsActiveFiles() {
        var live = LiveState()
        for index in 0..<100 {
            live.apply(.fileStarted(jobId: 1, path: "/\(index)", size: 1))
        }
        XCTAssertEqual(live.activeFiles.count, LiveState.maxActiveFiles)
        XCTAssertEqual(live.activeFiles.last?.path, "/99")
    }
}
