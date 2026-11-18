// The shape of a migration: the app stops calling a model directly and calls leftspin.
//
//   LEFTSPIN_API=http://localhost:8080 LEFTSPIN_APP_KEY=pk_test_… swift run minimal
//
// Nothing here is specific to a demo app: sign in with the id you already have, stream
// a reply, and (optionally) record a conversion. An iOS app does exactly this inside a
// SwiftUI view; this target exists so the path can be run from a terminal.

import LeftspinClient
import Foundation

@main
struct Minimal {
    static func main() async {
        let env = ProcessInfo.processInfo.environment
        guard let baseURL = URL(string: env["LEFTSPIN_API"] ?? "http://localhost:8080") else {
            fail("LEFTSPIN_API is not a URL")
        }
        guard let appKey = env["LEFTSPIN_APP_KEY"], !appKey.isEmpty else {
            fail("LEFTSPIN_APP_KEY is required (pk_…)")
        }

        let client = LeftspinClient(baseURL: baseURL, appKey: appKey)
        do {
            // 1. the only credential the app holds: the publishable key, exchanged for a JWT
            let session = try await client.signIn(
                externalUserId: "device-\(UUID().uuidString.prefix(8))"
            )
            print("signed in as \(session.user.externalId) (\(session.token.prefix(12))…)")

            // 2. the call site that used to be a direct provider request
            print("\nstreaming: ", terminator: "")
            fflush(stdout)
            var text = ""
            for try await event in try await client.chat("Say hello in one short sentence.") {
                if let delta = event.delta {
                    text += delta
                    FileHandle.standardOutput.write(Data(delta.utf8))
                }
                if event.type == "run.completed" { break }
            }
            print("\n\nreply (\(text.count) chars)")

            // 3. a conversion signal — the reason the backend exists at all
            // the Bool is `deduplicated`, not "succeeded": false means this call recorded it
            let duplicate = try await client.emitEvent(
                "onboarding_completed",
                dedupKey: session.user.externalId
            )
            print("conversion \(duplicate ? "already counted (dedup key seen)" : "accepted")")

            let usage = try await client.usage()
            print("usage this \(usage.window): \(usage.user.costMicros)µ$")
            exit(text.isEmpty ? 1 : 0)
        } catch {
            fail("\(error)")
        }
    }

    static func fail(_ message: String) -> Never {
        FileHandle.standardError.write(Data("failed: \(message)\n".utf8))
        exit(1)
    }
}
