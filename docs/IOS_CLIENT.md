# Using LeftspinClient from a native iOS (SwiftUI/UIKit) app

Two paths: **use the Swift client** (`packages/client-swift`, recommended) or write the ~120 lines yourself
(appendix below, same API). The TypeScript SDK in `packages/client-ts` is for React Native/Expo and the CLI.

## Before you start: two things that bite

**1. Base URL.** In the simulator `http://localhost:8080` reaches your Mac. On a physical iPhone
`localhost` is the phone, so use your Mac's LAN IP (`ipconfig getifaddr en0`) or, better, an HTTPS
tunnel (`cloudflared tunnel --url http://localhost:8080`).

**2. App Transport Security.** iOS blocks cleartext HTTP. For development only, add to `Info.plist`:

```xml
<key>NSAppTransportSecurity</key>
<dict>
  <key>NSAllowsLocalNetworking</key>
  <true/>
</dict>
```

Loopback is usually exempt already; the LAN case is not. Never ship `NSAllowsArbitraryLoads`.

## Identity model

- The app ships the **publishable key** (`pk_test_…`) — treat it as public. It can only mint a session.
- Your **secret key** (`sk_test_…`) stays on your server. It is used by the workbench/CLI, never in the app.
- `POST /v1/session` returns a short-lived JWT bound to `(app, user)`. Keep it in memory, not in
  `UserDefaults`; mint a new one on launch.

## Add the package

```swift
// Xcode → File → Add Package Dependencies… → Add Local…
../mobile-agent-backend/packages/client-swift
```

```swift
import LeftspinClient

let client = LeftspinClient(baseURL: URL(string: "http://localhost:8080")!, appKey: publishableKey)
try await client.signIn(externalUserId: "device-user-1")
for try await event in try await client.chat("hello") { print(event.delta ?? "") }
```

Everything below is the no-dependency version, kept for reference.

## The client (appendix)

```swift
import Foundation

struct Session: Decodable {
    struct User: Decodable { let id: String; let externalId: String }
    let token: String
    let expiresAt: Int
    let user: User
}

struct RunHandle: Decodable {
    let runId: String
    let status: String
    let streamUrl: String
}

enum LeftspinClientError: Error { case http(Int, String) }

actor MinimalClient {
    let baseURL: URL          // http://localhost:8080 in the simulator
    let publishableKey: String
    private var token: String?

    init(baseURL: URL, publishableKey: String) {
        self.baseURL = baseURL
        self.publishableKey = publishableKey
    }

    private func request(_ path: String, method: String = "GET", body: [String: Any]? = nil) -> URLRequest {
        var req = URLRequest(url: baseURL.appendingPathComponent(path))
        req.httpMethod = method
        req.setValue("application/json", forHTTPHeaderField: "Content-Type")
        if let token { req.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization") }
        if let body { req.httpBody = try? JSONSerialization.data(withJSONObject: body) }
        return req
    }

    private func send<T: Decodable>(_ req: URLRequest, as: T.Type) async throws -> T {
        let (data, response) = try await URLSession.shared.data(for: req)
        let code = (response as? HTTPURLResponse)?.statusCode ?? 0
        guard (200..<300).contains(code) else {
            throw LeftspinClientError.http(code, String(data: data, encoding: .utf8) ?? "")
        }
        return try JSONDecoder().decode(T.self, from: data)
    }

    // 1. publishable key -> user JWT
    func signIn(externalUserId: String) async throws -> Session {
        let req = request("/v1/session", method: "POST", body: [
            "app_key": publishableKey,
            "external_user_id": externalUserId,
            "meta": ["platform": "ios", "source": "organic"],
        ]).withJSONKeyCoding()
        let session = try await send(req, as: Session.self)
        token = session.token
        return session
    }

    // 2. start work (chat, studio_job, subscription_audit)
    func createRun(workflow: String, input: [String: Any]) async throws -> RunHandle {
        try await send(request("/v1/runs", method: "POST", body: [
            "workflow": workflow,
            "input": input,
        ]), as: RunHandle.self)
    }

    /// 3. stream events. Resumable: pass the last seen id as `after`.
    func stream(runId: String, after: Int? = nil) -> AsyncThrowingStream<(String, [String: Any]), Error> {
        AsyncThrowingStream { continuation in
            Task {
                var path = "/v1/runs/\(runId)/events?follow=1"
                if let after { path += "&after=\(after)" }
                do {
                    let (bytes, response) = try await URLSession.shared.bytes(for: request(path))
                    let code = (response as? HTTPURLResponse)?.statusCode ?? 0
                    guard code == 200 else { throw LeftspinClientError.http(code, "stream failed") }

                    var event = "message"
                    var data = ""
                    for try await line in bytes.lines {
                        if line.hasPrefix("event:") {
                            event = line.dropFirst(6).trimmingCharacters(in: .whitespaces)
                        } else if line.hasPrefix("data:") {
                            data += line.dropFirst(5).trimmingCharacters(in: .whitespaces)
                        } else if line.isEmpty {
                            if event == "stream.end" { break }
                            if let json = try? JSONSerialization.jsonObject(with: Data(data.utf8)) as? [String: Any] {
                                continuation.yield((event, json))
                            }
                            event = "message"; data = ""
                        }
                    }
                    continuation.finish()
                } catch { continuation.finish(throwing: error) }
            }
        }
    }

    // 4. human-in-the-loop: publish/cancel only happens after this
    func approve(runId: String, approvalId: String, decision: String = "approve") async throws {
        let (_, response) = try await URLSession.shared.data(for: request(
            "/v1/runs/\(runId)/approve", method: "POST",
            body: ["approval_id": approvalId, "decision": decision]))
        let code = (response as? HTTPURLResponse)?.statusCode ?? 0
        guard (200..<300).contains(code) else { throw LeftspinClientError.http(code, "approve failed") }
    }
}

private extension URLRequest {
    /// the API uses snake_case; nothing to do here, kept for clarity at call sites
    func withJSONKeyCoding() -> URLRequest { self }
}
```

Usage:

```swift
let client = MinimalClient(baseURL: URL(string: "http://localhost:8080")!, publishableKey: pk)
_ = try await client.signIn(externalUserId: "device-user-1")

let run = try await client.createRun(workflow: "studio_job", input: ["prompt": "coffee poster"])
for try await (type, data) in client.stream(runId: run.runId) {
    switch type {
    case "token":           print(data["delta"] ?? "")
    case "artifact.created": print("image:", data["url"] ?? "")
    case "run.needs_input":
        try await client.approve(runId: run.runId, approvalId: data["approval_id"] as! String)
    default: break
    }
}
```

## What works and what doesn't in a native app

| Feature | Native iOS today |
|---|---|
| Chat streaming, SSE resume | ✅ |
| Durable jobs, approvals, artifacts | ✅ (artifacts are plain signed URLs, use `AsyncImage`) |
| Per-user memory | ✅ |
| Notifications | ⚠️ inbox + polling works; **push is Expo-only** right now (the sandbox uses the Expo Push Service). Direct APNs is stage 2 — `POST /v1/devices` takes a token, but the delivery adapter is Expo. |
| Key rotation | ✅ rotates and revokes tokens within ~10s |
