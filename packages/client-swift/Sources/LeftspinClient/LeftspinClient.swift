import Foundation

/// Client for the Leftspin App Harness (and App Harness Cloud).
///
/// The app only ever holds the **publishable** key (`pk_test_…`); it exchanges it for
/// a short-lived user token. Provider keys, prompts and job logic stay server-side.
///
/// ```swift
/// let client = LeftspinClient(baseURL: URL(string: "http://localhost:8080")!, appKey: pk)
/// try await client.signIn(externalUserId: "device-user-1")
///
/// for try await event in try await client.chat("plan my week") {
///     if let delta = event.delta { print(delta, terminator: "") }
/// }
/// ```
public final class LeftspinClient: @unchecked Sendable {
    public let baseURL: URL
    public let appKey: String

    private let session: URLSession
    private let lock = NSLock()
    private var token: String?
    private var externalUserId: String?
    private var expiresAt: Date?

    public init(baseURL: URL, appKey: String, urlSession: URLSession = .shared) {
        self.baseURL = baseURL
        self.appKey = appKey
        self.session = urlSession
    }

    // MARK: - session

    @discardableResult
    public func signIn(externalUserId: String, meta: [String: Any]? = nil) async throws -> LeftspinSession {
        var body: [String: Any] = ["app_key": appKey, "external_user_id": externalUserId]
        if let meta { body["meta"] = meta }

        let (data, _) = try await rawRequest(path: "/v1/session", method: "POST", body: body, authorized: false)
        let session: LeftspinSession = try decode(data)
        store(token: session.token, expiresAt: session.expiresAtDate, externalUserId: externalUserId)
        return session
    }

    /// Synchronous so the lock is never held across a suspension point.
    private func store(token: String, expiresAt: Date, externalUserId: String) {
        lock.lock()
        defer { lock.unlock() }
        self.token = token
        self.expiresAt = expiresAt
        self.externalUserId = externalUserId
    }

    public var currentToken: String? {
        lock.lock(); defer { lock.unlock() }
        return token
    }

    // MARK: - runs

    public enum Workflow: String, Sendable {
        case chat
        case studioJob = "studio_job"
        case subscriptionAudit = "subscription_audit"
    }

    @discardableResult
    public func createRun(
        _ workflow: Workflow,
        input: [String: Any],
        idempotencyKey: String? = nil,
        clientContext: [String: Any] = [:],
        scheduleAt: Date? = nil
    ) async throws -> RunHandle {
        var body: [String: Any] = ["workflow": workflow.rawValue, "input": input, "client_context": clientContext]
        if let idempotencyKey { body["idempotency_key"] = idempotencyKey }
        if let scheduleAt {
            body["schedule_at"] = ISO8601DateFormatter().string(from: scheduleAt)
        }
        let data = try await request(path: "/v1/runs", method: "POST", body: body)
        return try decode(data)
    }

    public func getRun(_ runId: String) async throws -> RunDetail {
        let data = try await request(path: "/v1/runs/\(runId)", method: "GET")
        let envelope: RunEnvelope = try decode(data)
        return RunDetail(
            run: envelope.run,
            steps: envelope.steps,
            approvals: envelope.approvals,
            artifacts: envelope.artifacts,
            sideEffects: envelope.sideEffects
        )
    }

    public func listRuns() async throws -> [RunSummary] {
        let data = try await request(path: "/v1/runs", method: "GET")
        struct Envelope: Decodable { let runs: [RunSummary] }
        return try decode(data, as: Envelope.self).runs
    }

    public func approve(_ runId: String, approvalId: String, decision: String = "approve", note: String? = nil) async throws {
        var body: [String: Any] = ["approval_id": approvalId, "decision": decision]
        if let note { body["note"] = note }
        _ = try await request(path: "/v1/runs/\(runId)/approve", method: "POST", body: body)
    }

    public func cancel(_ runId: String) async throws {
        _ = try await request(path: "/v1/runs/\(runId)/cancel", method: "POST")
    }

    /// Create a chat run and stream its events. The stream is resumable: pass the
    /// last sequence number you saw as `after` and nothing is lost or duplicated.
    public func chat(
        _ message: String,
        clientContext: [String: Any] = [:]
    ) async throws -> AsyncThrowingStream<RunEvent, Error> {
        let run = try await createRun(.chat, input: ["message": message], clientContext: clientContext)
        return streamRun(runId: run.runId)
    }

    // MARK: - streaming

    /// Server-sent events for a run. `follow: false` replays what already exists.
    public func streamRun(runId: String, after: Int? = nil, follow: Bool = true) -> AsyncThrowingStream<RunEvent, Error> {
        AsyncThrowingStream { continuation in
            let task = Task {
                do {
                    var query = "follow=\(follow ? "1" : "0")"
                    if let after { query += "&after=\(after)" }
                    let url = Self.makeURL(baseURL: baseURL, path: "/v1/runs/\(runId)/events?\(query)")

                    var req = URLRequest(url: url)
                    if let token = currentToken {
                        req.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
                    }
                    req.setValue("text/event-stream", forHTTPHeaderField: "Accept")

                    let (bytes, response) = try await session.bytes(for: req)
                    let status = (response as? HTTPURLResponse)?.statusCode ?? 0
                    guard status == 200 else {
                        throw LeftspinClientError.http(status: status, code: "stream_failed", message: "stream returned \(status)")
                    }

                    var parser = SSEParser()
                    var pending = Data()
                    for try await byte in bytes {
                        pending.append(byte)
                        // flush on frame boundaries so tokens arrive as they are written
                        if byte == 0x0A && pending.count > 1 {
                            for frame in parser.feed(pending) {
                                if frame.type == "stream.end" {
                                    continuation.finish()
                                    return
                                }
                                guard let value = try? JSONDecoder().decode(JSONValue.self, from: Data(frame.data.utf8)) else {
                                    continue
                                }
                                continuation.yield(RunEvent(seq: frame.id, type: frame.type, data: value))
                            }
                            pending.removeAll(keepingCapacity: true)
                        }
                    }
                    continuation.finish()
                } catch {
                    continuation.finish(throwing: error)
                }
            }
            continuation.onTermination = { _ in task.cancel() }
        }
    }

    // MARK: - memory, usage, ledger

    public func memory() async throws -> [MemoryEntry] {
        let data = try await request(path: "/v1/memory", method: "GET")
        struct Envelope: Decodable { let memories: [MemoryEntry] }
        return try decode(data, as: Envelope.self).memories
    }

    public func remember(_ key: String, value: String) async throws {
        _ = try await request(path: "/v1/memory", method: "POST", body: ["key": key, "value": value])
    }

    public func forget(_ key: String) async throws {
        _ = try await request(path: "/v1/memory/\(key)", method: "DELETE")
    }

    public func usage(window: String = "month") async throws -> UsageReport {
        let data = try await request(path: "/v1/usage?window=\(window)", method: "GET")
        return try decode(data)
    }

    public func ledger(verify: Bool = true) async throws -> LedgerReport {
        let data = try await request(path: "/v1/ledger?verify=\(verify ? "1" : "0")", method: "GET")
        return try decode(data)
    }

    /// Client-side conversion event. The server deduplicates by `(app, key)`.
    @discardableResult
    public func emitEvent(_ name: String, payload: [String: Any] = [:], dedupKey: String? = nil) async throws -> Bool {
        var body: [String: Any] = ["name": name, "payload": payload]
        if let dedupKey { body["dedup_key"] = dedupKey }
        let data = try await request(path: "/v1/events", method: "POST", body: body)
        struct Envelope: Decodable { let deduplicated: Bool }
        return try decode(data, as: Envelope.self).deduplicated
    }

    // MARK: - transport

    private func request(path: String, method: String, body: [String: Any]? = nil) async throws -> Data {
        do {
            let (data, _) = try await rawRequest(path: path, method: method, body: body, authorized: true)
            return data
        } catch LeftspinClientError.http(let status, _, _) where status == 401 {
            // token expired mid-session: mint a new one once, then retry
            guard let externalUserId else { throw LeftspinClientError.unauthorized }
            try await signIn(externalUserId: externalUserId)
            let (data, _) = try await rawRequest(path: path, method: method, body: body, authorized: true)
            return data
        }
    }

    private func rawRequest(
        path: String,
        method: String,
        body: [String: Any]? = nil,
        authorized: Bool
    ) async throws -> (Data, HTTPURLResponse) {
        var req = URLRequest(url: Self.makeURL(baseURL: baseURL, path: path))
        req.httpMethod = method
        req.setValue("application/json", forHTTPHeaderField: "Content-Type")
        if authorized, let token = currentToken {
            req.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
        }
        if let body {
            req.httpBody = try JSONSerialization.data(withJSONObject: body)
        }

        let data: Data
        let response: URLResponse
        do {
            (data, response) = try await session.data(for: req)
        } catch {
            throw LeftspinClientError.transport(error.localizedDescription)
        }
        guard let http = response as? HTTPURLResponse else {
            throw LeftspinClientError.transport("no http response")
        }
        guard (200..<300).contains(http.statusCode) else {
            let message = (try? JSONSerialization.jsonObject(with: data) as? [String: Any])
                .flatMap { $0?["error"] as? [String: Any] }
                .flatMap { $0["message"] as? String } ?? "request failed"
            let code = (try? JSONSerialization.jsonObject(with: data) as? [String: Any])
                .flatMap { $0?["error"] as? [String: Any] }
                .flatMap { $0["code"] as? String } ?? "error"
            throw LeftspinClientError.http(status: http.statusCode, code: code, message: message)
        }
        return (data, http)
    }

    /// `path` may carry a query string; it must be parsed, not percent-encoded.
    static func makeURL(baseURL: URL, path: String) -> URL {
        guard var components = URLComponents(url: baseURL.appendingPathComponent(path.split(separator: "?").first.map(String.init) ?? path), resolvingAgainstBaseURL: false) else {
            return baseURL
        }
        if let query = path.split(separator: "?", maxSplits: 1).dropFirst().first {
            components.query = String(query)
        }
        return components.url ?? baseURL
    }

    private func decode<T: Decodable>(_ data: Data, as type: T.Type = T.self) throws -> T {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        do {
            return try decoder.decode(T.self, from: data)
        } catch {
            throw LeftspinClientError.decoding(String(describing: error))
        }
    }
}

private struct RunEnvelope: Decodable {
    let run: RunSummary
    let steps: [RunStep]
    let approvals: [Approval]
    let artifacts: [Artifact]
    let sideEffects: [SideEffect]
}
