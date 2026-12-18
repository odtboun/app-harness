# Naming — the glossary

> Read before any Leftspin work in this repo or `app-sdk`. As of **18 Nov 2026**.
> If a document, comment or commit message disagrees with this file, this file is right and the other
> thing is a defect. Where a word is ambiguous, the resolution is **pre-decided here**, not per file.

## 1. The map

**The service is the Harness. The library is the SDK. "Runtime" is not a product name.**

| Artifact | Name | Identifiers |
|---|---|---|
| service, self-hosted | **Leftspin App Harness** (App Harness) | repo `odtboun/app-harness`, crate `crates/harness`, binary `harness`, DB `app_harness`, role `harness_app`, bucket `app-harness-artifacts`, env `HARNESS_*`, image `app-harness:allinone` |
| service, hosted | **Leftspin Cloud** (plans: Hobby · Solo · Plus) | private repo `odtboun/leftspin-cloud`; control plane in front of the same image |
| embedded library | **Leftspin App SDK** (App SDK) | repo `odtboun/app-sdk`, npm `leftspin-sdk`, bin `leftspin` |
| thin clients | **Leftspin API clients** | `packages/client-ts` (npm `leftspin-client`, class `LeftspinClient`), `packages/client-swift` (module `LeftspinClient`) |

Commands: operator `harness serve|worker|migrate|seed|doctor`; developer
`leftspin init|run|dev|eval|call|bench` (plus `leftspin init --api`, `push`, `runs` for a deployment).

Licences: **SDK MIT**, **App Harness and API clients Apache-2.0** (repos still private). BSL is dropped.

## 2. Pre-decided ambiguities

These are the cases that would otherwise be resolved differently in every file.

| Ambiguity | Decision |
|---|---|
| Class name for the SDK's entry point | **Shipped: `createHarness()` returning `AppHarness`.** Renaming it to `Leftspin` is *proposed*, not shipped — do not write code or docs against `Leftspin` until the package exports it. |
| Does a `RemoteHarness` class exist? | **Yes** — `RemoteHarness` and `createRemoteHarness()` (`src/remote/client.ts`), exported from the package. Folding it into one class with a `Store` is *proposed*, not implemented. |
| The SKU ladder | **SDK → Gateway → Harness → Studio → Enterprise**, Partner alongside. The tier formerly called "Runtime" is the **Harness** plan; the free rung is the **SDK**. |
| "runtime A / B / C" | **Allowed only** as the defined execution environments of `EXECUTION_ENVIRONMENTS.md`, always with the letter, never as the product. |
| "general harness", "Pi harness", "coding harness" | **Allowed.** Other people's harnesses, always lowercase and qualified. |
| "Node runtime", "runtime dependencies", "at runtime" | **Allowed.** Generic technology sense. |
| `leftspin/` app-context dir, `leftspin.config.ts`, `LEFTSPIN_*` | **Unchanged.** Brand strings, not product names. |
| compose project/service/volumes | **Unchanged** (`leftspin`); only the image tag is `app-harness:*`. |

## 3. Never write these

- "the runtime" for our service → **the App Harness** (then "the harness")
- "harness" / "App Harness" for the library → **the SDK**
- npm package `app-harness` or `@leftspin/harness` → **`leftspin-sdk`**
- `agentos`, `AgentOS`, `agentos_app`, `AGENTS_*` → **none of these exist**
- BSL / BUSL 1.1 → **MIT (SDK), Apache-2.0 (service, clients)**

## 4. Two traps that cost a day each

1. **The migrator has no applied-migrations table.** It replays every file on every boot. Every migration
   must be idempotent, and a change for existing databases belongs **in the old file**, not a new one.
2. **The session API response still carries a `runtime` object** (`{llmProvider, liveLlm, …}`). It is
   public API and has not been renamed — do not assume it is `harness`.

## 5. Verification (run before you say "renamed")

```bash
grep -rn '@leftspin/harness\|RemoteHarness\|interface Harness' docs/ src/ packages/  # expect 0
grep -rn 'agentos\|AgentOS\|AGENTS_' docs/ src/ packages/                          # expect 0
grep -rni 'busl\|bsl 1.1' docs/                                                     # expect 0
grep -rn 'the runtime' docs/                                                        # only §2 exceptions
```

Any remaining hit is listed with a reason, not silently accepted. `git diff` is the review surface — read
the sentence around every hit, because a blanket replace turns "we don't build the runtime" into nonsense.
