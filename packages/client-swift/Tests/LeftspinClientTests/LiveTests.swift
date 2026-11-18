import XCTest
@testable import LeftspinClient

/// Integration tests against a running sandbox. Skipped unless AGENTOS_APP_KEY is set:
///
///   AGENTOS_APP_KEY=$(python3 -c "import json;print(json.load(open('.data/demo-apps.json'))['apps'][0]['app_key'])") \
///     swift test --filter LiveTests
final class LiveTests: XCTestCase {
    private func client() throws -> LeftspinClient {
        guard let key = ProcessInfo.processInfo.environment["AGENTOS_APP_KEY"], !key.isEmpty else {
            throw XCTSkip("set AGENTOS_APP_KEY to run live tests")
        }
        let url = URL(string: ProcessInfo.processInfo.environment["AGENTOS_URL"] ?? "http://localhost:8080")!
        return LeftspinClient(baseURL: url, appKey: key)
    }

    func testChatRoundTrip() async throws {
        let client = try client()
        let session = try await client.signIn(externalUserId: "swift-\(Int(Date().timeIntervalSince1970))")
        XCTAssertFalse(session.token.isEmpty)

        let run = try await client.createRun(.chat, input: ["message": "say hi in three words"])
        var streamed = ""
        for try await event in client.streamRun(runId: run.runId) {
            if let delta = event.delta { streamed += delta }
        }
        let detail = try await client.getRun(run.runId)
        XCTAssertEqual(detail.run.status, .completed)
        XCTAssertEqual(detail.run.text, streamed)
        XCTAssertFalse(streamed.isEmpty)

        let usage = try await client.usage()
        XCTAssertGreaterThanOrEqual(usage.app.protectedUsers, 1)
    }

    func testStudioJobApprovalGate() async throws {
        let client = try client()
        _ = try await client.signIn(externalUserId: "swift-studio-\(Int(Date().timeIntervalSince1970))")

        let run = try await client.createRun(.studioJob, input: ["prompt": "swift sdk drill poster"])
        var approvalId: String?
        for try await event in client.streamRun(runId: run.runId) {
            if event.type == "run.needs_input" {
                approvalId = event.data["approval_id"]?.stringValue
                break
            }
        }
        let waiting = try await client.getRun(run.runId)
        XCTAssertEqual(waiting.run.status, .waiting)
        XCTAssertEqual(waiting.sideEffects.count, 0, "nothing irreversible before approval")

        let id = try XCTUnwrap(approvalId ?? waiting.pendingApproval?.id)
        try await client.approve(run.runId, approvalId: id, decision: "approve")

        var completed = false
        for _ in 0..<30 {
            try await Task.sleep(nanoseconds: 500_000_000)
            let detail = try await client.getRun(run.runId)
            if detail.run.status == .completed { completed = true; break }
        }
        XCTAssertTrue(completed)
        let done = try await client.getRun(run.runId)
        XCTAssertEqual(done.sideEffects.count, 1)
        XCTAssertEqual(done.artifacts.count, 2)
    }
}
