# The smallest migration

One file, one dependency, and it runs. This is the whole client surface a mobile app
needs after moving its AI backend to leftspin:

```bash
# from this directory
LEFTSPIN_API=http://localhost:8080 \
LEFTSPIN_APP_KEY=pk_test_… \
swift run minimal
```

```
signed in as device-B570F062 (eyJ0eXAiOiJK…)
streaming: Good question. Here's the short version: …
reply (301 chars)
conversion accepted
usage this month: 97µ$
```

Three calls, in order:

1. `signIn(externalUserId:)` — the app's existing user id becomes the tenant. The app
   holds only `pk_…`; the server exchanges it for a one-hour JWT.
2. `chat(_:)` — an `AsyncThrowingStream` of `RunEvent`. The run is durable before the
   first token: close the app, the run continues, and `streamRun(runId:after:)` replays
   from the last `seq` you saw.
3. `emitEvent(_:dedupKey:)` — a conversion, deduplicated per app so a retry does not
   double-count. The `Bool` is *duplicated*, so `false` means this call recorded it.

On iOS the same three calls sit inside a SwiftUI view; the only extra step is the
`Info.plist` ATS entry for a non-localhost URL (see `docs/IOS_CLIENT.md`).

`swift run` needs macOS 12+ and the SDK at `../../packages/client-swift`, which is wired in
`Package.swift` by path — no registry, no version to pin for a local check.
