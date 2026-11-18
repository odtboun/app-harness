import XCTest
@testable import LeftspinClient

final class StubProtocol: URLProtocol {
    static var handler: ((URLRequest) -> (Int, String, String))?

    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }

    override func startLoading() {
        guard let handler = Self.handler else {
            client?.urlProtocol(self, didFailWithError: URLError(.badServerResponse))
            return
        }
        let (status, body, contentType) = handler(request)
        let response = HTTPURLResponse(
            url: request.url!,
            statusCode: status,
            httpVersion: "HTTP/1.1",
            headerFields: ["Content-Type": contentType]
        )!
        client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
        client?.urlProtocol(self, didLoad: Data(body.utf8))
        client?.urlProtocolDidFinishLoading(self)
    }

    override func stopLoading() {}
}

final class LeftspinClientTests: XCTestCase {
    private func makeClient() -> LeftspinClient {
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [StubProtocol.self]
        return LeftspinClient(
            baseURL: URL(string: "http://test.local")!,
            appKey: "pk_test_abc",
            urlSession: URLSession(configuration: config)
        )
    }

    private let sessionJSON = """
    {"token":"jwt-token","expires_at":1893456000,
     "user":{"id":"user-1","external_id":"device-user"},
     "app":{"id":"app-1","name":"Luma","slug":"luma"},
     "runtime":{"llm_provider":"mock","media_provider":"mock","live_llm":false,"live_media":false}}
    """

    func testSignInDecodesSession() async throws {
        StubProtocol.handler = { request in
            XCTAssertEqual(request.url?.path, "/v1/session")
            XCTAssertEqual(request.httpMethod, "POST")
            return (200, self.sessionJSON, "application/json")
        }
        let client = makeClient()
        let session = try await client.signIn(externalUserId: "device-user")
        XCTAssertEqual(session.token, "jwt-token")
        XCTAssertEqual(session.user.id, "user-1")
        XCTAssertEqual(session.user.externalId, "device-user")
        XCTAssertEqual(session.app.slug, "luma")
        XCTAssertEqual(client.currentToken, "jwt-token")
    }

    func testCreateRunAndAuthorize() async throws {
        var sawAuthorization: String?
        StubProtocol.handler = { request in
            XCTAssertEqual(request.url?.path, "/v1/runs")
            sawAuthorization = request.value(forHTTPHeaderField: "Authorization")
            return (200, #"{"run_id":"run-1","status":"queued","stream_url":"http://test.local/v1/runs/run-1/events"}"#, "application/json")
        }
        let client = makeClient()
        StubProtocol.handler = { request in
            if request.url?.path == "/v1/session" { return (200, self.sessionJSON, "application/json") }
            sawAuthorization = request.value(forHTTPHeaderField: "Authorization")
            return (200, #"{"run_id":"run-1","status":"queued","stream_url":"http://test.local/v1/runs/run-1/events"}"#, "application/json")
        }
        try await client.signIn(externalUserId: "device-user")
        let run = try await client.createRun(.studioJob, input: ["prompt": "coffee"])
        XCTAssertEqual(run.runId, "run-1")
        XCTAssertEqual(sawAuthorization, "Bearer jwt-token")
    }

    func testSSEParserHandlesSplitChunks() {
        var parser = SSEParser()
        XCTAssertTrue(parser.feed("id: 1\nevent: token\nda").isEmpty)
        let frames = parser.feed("ta: {\"delta\":\"Hel\"}\n\nid: 2\nevent: token\ndata: {\"delta\":\"lo\"}\n\n")
        XCTAssertEqual(frames.count, 2)
        XCTAssertEqual(frames[0].id, 1)
        XCTAssertEqual(frames[0].type, "token")
        XCTAssertEqual(frames[0].data, #"{"delta":"Hel"}"#)
        XCTAssertEqual(frames[1].id, 2)
    }

    func testSSEParserIgnoresCommentsAndEmptyData() {
        var parser = SSEParser()
        let frames = parser.feed(": keep-alive\n\nid: 7\nevent: run.progress\ndata: {\"percent\":40}\n\n")
        XCTAssertEqual(frames.count, 1)
        XCTAssertEqual(frames[0].id, 7)
        XCTAssertEqual(frames[0].type, "run.progress")
    }

    func testQuotaErrorSurfacesCode() async throws {
        StubProtocol.handler = { request in
            if request.url?.path == "/v1/session" { return (200, self.sessionJSON, "application/json") }
            return (402, #"{"error":{"code":"quota_exceeded","message":"daily limit reached"}}"#, "application/json")
        }
        let client = makeClient()
        try await client.signIn(externalUserId: "device-user")
        do {
            _ = try await client.createRun(.chat, input: ["message": "hi"])
            XCTFail("expected an error")
        } catch let error as LeftspinClientError {
            guard case .http(let status, let code, let message) = error else {
                return XCTFail("wrong error: \(error)")
            }
            XCTAssertEqual(status, 402)
            XCTAssertEqual(code, "quota_exceeded")
            XCTAssertEqual(message, "daily limit reached")
        }
    }

    func testGetRunDecodesJournalAndSideEffects() async throws {
        let body = """
        {"run":{"id":"run-1","workflow":"studio_job","status":"completed",
                "output":{"published":true,"text":"done"},"error":null,"attempts":0,
                "cost_micros":120,"created_at":"2026-01-01T00:00:00Z","finished_at":null,"waiting_on":null},
         "steps":[{"name":"plan","status":"completed","attempt":1,"error":null,"started_at":null,"finished_at":null}],
         "approvals":[{"id":"ap-1","step":"approve_publish","status":"approved","payload":{}}],
         "artifacts":[{"id":"a-1","kind":"image","content_type":"image/png","size":10,"meta":{}}],
         "side_effects":[{"kind":"publish","status":"applied","idempotency_key":"publish:run-1","result":{}}]}
        """
        StubProtocol.handler = { request in
            if request.url?.path == "/v1/session" { return (200, self.sessionJSON, "application/json") }
            return (200, body, "application/json")
        }
        let client = makeClient()
        try await client.signIn(externalUserId: "device-user")
        let detail = try await client.getRun("run-1")
        XCTAssertEqual(detail.run.status, .completed)
        XCTAssertEqual(detail.run.published, true)
        XCTAssertEqual(detail.run.text, "done")
        XCTAssertEqual(detail.steps.first?.attempt, 1)
        XCTAssertEqual(detail.sideEffects.count, 1)
        XCTAssertEqual(detail.approvals.first?.isPending, false)
    }
}
