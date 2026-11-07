# AgentOS Swift SDK

Native iOS/macOS client for the AgentOS runtime. Calls the same HTTP API as `@agentos/sdk`, with no
dependencies — just Foundation + URLSession.

```swift
.package(path: "../mobile-agent-backend/packages/sdk-swift")   // local
// or, once published: .package(url: "https://github.com/odtboun/mobile-agent-backend", from: "0.1.0")
```

```swift
import AgentOS

let client = AgentOS(baseURL: URL(string: "http://localhost:8080")!, appKey: publishableKey)
try await client.signIn(externalUserId: "device-user-1")

// streaming chat
for try await event in try await client.chat("plan my week") {
    if let delta = event.delta { print(delta, terminator: "") }
}

// durable job with a human approval gate
let run = try await client.createRun(.studioJob, input: ["prompt": "coffee poster, warm light"])
for try await event in client.streamRun(runId: run.runId) {
    switch event.type {
    case "artifact.created": print("image:", event.data["url"]?.stringValue ?? "")
    case "run.needs_input":  try await client.approve(run.runId, approvalId: event.data["approval_id"]!.stringValue!)
    default: break
    }
}
let detail = try await client.getRun(run.runId)   // steps, approvals, artifacts, side effects
```

## What's covered

`signIn` · `createRun` · `streamRun` (resumable SSE) · `chat` · `getRun` · `listRuns` · `approve` ·
`cancel` · `memory`/`remember`/`forget` · `usage` · `ledger` · `emitEvent` · typed `AgentOSError` with
the server's stable `code` (`quota_exceeded`, `unauthorized`, …) · automatic re-sign-in once on 401.

Push is not in this package: the runtime currently delivers through the Expo Push Service, so a native
app reads notifications from the inbox. Direct APNs is stage 2.

## Tests

```bash
swift test                                              # 6 unit tests, no network
AGENTOS_APP_KEY=pk_test_… swift test --filter LiveTests  # against a running sandbox
```

The live tests exercise the real path: streaming tokens, text equality with the journaled output,
usage, and the studio job's approval gate (nothing published before `approve`, exactly one side
effect after).

## Notes

- iOS 15+/macOS 12+ (uses `URLSession.bytes`).
- The app ships the **publishable** key only. The secret key belongs on the workbench/CLI.
- Cleartext HTTP needs an ATS exception for device testing — see `docs/IOS_CLIENT.md`.
