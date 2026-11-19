# OSS boundary — what is free and what is paid

> **Status: decided for the name change, still not published.** `LICENSE` is Apache-2.0 and
> `crates/harness/Cargo.toml` declares it; the repository stays private until the founder publishes
> it. This document records the split so it is concrete and reviewable.

---

## 1. The decision, in one paragraph

The **App Harness is Apache-2.0, in full**. The service in this repo — `crates/`, migrations,
`compose.yaml`, `Dockerfile`, `Makefile`, `scripts/`, `infra/`, `.github/` — is the whole product, and
it is free to read, build, run and self-host, including in production, including for other people's
users. The embedded library (`leftspin-sdk`, in the App SDK repo) is **MIT**, because it is copied into
customer apps and a legal review on the adoption path costs more than it protects. The **API clients**
(TypeScript and Swift) are **Apache-2.0**: they ship inside app binaries, so the explicit patent grant
and trademark clause are worth the two extra clauses. What is paid is **App Harness Cloud** — the
hosted version of exactly this binary, with upgrades, backups, and someone on call. The moat is the
operation, not a licence restriction.

| Half | Paths | License | The sentence it implements |
|---|---|---|---|
| Harness core — the product | `crates/`, `compose.yaml`, `Dockerfile`, `Makefile`, `scripts/`, `infra/`, `.github/` | **Apache-2.0** | "one container, your cloud, your keys" |
| Embedded SDK | `odtboun/app-sdk` (package `leftspin-sdk`) | **MIT** | "free to embed and ship" |
| API clients | `packages/client-ts` (TypeScript), `packages/client-swift` (Swift), `apps/demo-mobile`, `docs/`, `e2e/` | **Apache-2.0** | "copy it into your app and your pipeline" |

## 2. Why permissive, and what replaces the licence as a moat

The service was BSL 1.1 until the App Harness rename in November 2026: free to build and evaluate,
paid to serve real users, converting to Apache-2.0 four years out. **That licence is gone — `LICENSE`
is Apache-2.0 in full (§1)**, and the paragraph below is the record of why it changed, not a
description of the current terms. BSL was the right instrument while the source was the product and the
only thing worth reserving was *running it commercially*. It stopped being right once the product
became "the thing you self-host": a source-available licence on a self-hostable core is a
contradiction the buyer has to resolve in a legal review before they can even try it, and the first
question a platform team asks is "can we run this in production?" A "yes, but" answer loses the
evaluation.

So the reservation moves out of the licence and into the offering:

- **Apache-2.0** removes the review, the ambiguity, and the "is this open source?" question. It also
  matches what infrastructure buyers already accept (Kubernetes, Terraform, Postgres, Kafka).
- **The paid product is App Harness Cloud**: the same image, run by us, with upgrades, backups,
  multi-region, an SLA and a pager. A competitor may host the Apache-2.0 code; they would have to
  rebuild the operations, and that is the part customers are buying.
- **The SDK is MIT** because it is the widest funnel and the least defensible asset; friction there
  costs adoption and protects nothing.

What we give up, honestly: a rival cloud can offer "managed App Harness" without talking to us. What
we keep: the brand, the hosted operation, the SDK's gravity, and the fact that a customer who
self-hosts is a customer who chose us to do it.

## 3. Path by path

| Path | License | Why |
|---|---|---|
| `crates/` (the Rust service, binary `harness`) | Apache-2.0 | This *is* the product; self-hosting it is the promise. |
| `crates/harness/migrations/` | Apache-2.0 | The schema is part of the service. It ships under the same grant — a self-hoster needs the data model to run the thing. |
| `compose.yaml` | Apache-2.0 | A deployable topology of the licensed work; part of "one container". |
| `Dockerfile`, `deploy/` | Apache-2.0 | Builds and bootstraps the image a self-hoster runs. |
| `scripts/` | Apache-2.0 | Dev/CI scripts that boot and drive the App Harness (`dev.sh`, `worker.sh`, `ci.sh`, `harness`). |
| `Makefile` | Apache-2.0 | The single entrypoint that builds and runs the service (`make dev`, `make e2e`). |
| `infra/`, `.github/` | Apache-2.0 | Deployment IaC and CI config for the same work. |
| `packages/client-ts/` (TypeScript client) | Apache-2.0 | Embedded in customer apps and shipped to app stores; the patent grant is the safer default for something a legal team reads. Marked `"license"` in `package.json`. |
| `packages/client-swift/` | Apache-2.0 | Same reasoning; it is the iOS integration surface. **Not markable in `Package.swift`** — SwiftPM has no licence field — so it inherits from `LICENSES/Apache-2.0.txt` and from this table. |
| `apps/demo-mobile/` | Apache-2.0 | The reference integration customers copy when their own app is empty. |
| `docs/` | Apache-2.0 | Sales and adoption surface; quotes client code and API shapes. |
| `e2e/` | Apache-2.0 | The acceptance suite is the written-down contract: "does my deployment behave correctly?" A self-hoster must be able to run it and fork it. Trade-off accepted: a competitor can reuse the suite as a spec — it is worth more as proof than as a secret. |
| `LICENSE` (root) | Apache-2.0 text | The default for everything in this repo. |
| `LICENSES/MIT.txt` | MIT text | The grant the SDK repo uses. |

Rule of thumb for anything added later: **if it runs on the customer's box as part of the service,
Apache-2.0 here; if it is embedded in their app, it follows the client's licence; if it is the library
they import into their own backend, it belongs in the SDK repo under MIT.**

### The SDK is a separate artefact, and it is MIT

The App SDK repo (`odtboun/app-sdk`, package `leftspin-sdk`, CLI `leftspin`) does not live here and
is **MIT**. It is a library a customer imports into their own process — no account, no service — so MIT
costs nothing and removes one legal review from the adoption path. The word "harness" now means the
**service** in this repo (Leftspin App Harness); the library is the **App SDK**.

| Artefact | Repo | Licence | Why |
|---|---|---|---|
| `leftspin-sdk` (library + `leftspin` CLI) | `odtboun/app-sdk` | **MIT** | imported into a customer's app/backend; maximal adoption |
| App Harness (service, `harness` binary) | this repo | **Apache-2.0** | what a customer self-hosts, and what App Harness Cloud runs |
| API clients (TS + Swift), demo app, docs, `e2e/` | this repo | **Apache-2.0** | what a customer embeds and reads |

The contract between the two repos is not a licence question: it is
[`SDK_HARNESS_CONTRACT.md`](SDK_HARNESS_CONTRACT.md).

## 4. What a customer may do today, without paying or asking

- Clone the repo, read all of it, and build it.
- Run the whole local stack — `make setup`, `make dev`, `make e2e`, `make ios` — indefinitely, on their
  own machine, with real Postgres and MinIO.
- Self-host it in production, for their own users, on their own infrastructure. No key, no account, no
  time limit.
- Modify it, fork it, keep the fork private or publish it, and ship the modifications.
- Ship the API clients and the demo app inside a commercial app.
- Run it on behalf of another company, if they want to be that company's operator.

The one thing Apache-2.0 does not grant is the trademark: a fork is not "Leftspin App Harness", and it
may not present itself as the hosted product.

## 5. What is paid

- **App Harness Cloud** — the hosted deployment: upgrades, backups with restore drills, monitoring,
  an SLA and support. The same binary, operated by us.
- **A commercial agreement** for teams that want a support contract, an architecture review, or help
  migrating a backend. Optional; the licence never requires it.

Where the line gets fuzzy, it is not a licensing line any more — it is "do you want us to run it, or
will you?" Both are legitimate; only one has a bill.

## 6. Mechanics — what actually changed

- `LICENSE` (repo root) — full Apache License 2.0 text, copyright `2026 Omer Demirtas`. No parameters
  block, no Change Date, nothing to renew.
- `crates/harness/Cargo.toml` — `license = "Apache-2.0"`. The crate and the binary are both `harness`;
  `harness`.
- `LICENSES/Apache-2.0.txt` — canonical text, kept for the paths that reference it by file.
- `LICENSES/MIT.txt` — canonical MIT text, the grant the SDK repo uses.
- `packages/client-ts/package.json` — `"license": "Apache-2.0"`: the TypeScript API client, same grant as the
  Swift one. The MIT `leftspin-sdk` package lives in the App SDK repo, not here.
- `apps/demo-mobile/package.json` — `"license": "Apache-2.0"`.
- `packages/client-swift/Package.swift` — **deliberately has no licence field**; SwiftPM has none, and
  the package inherits Apache-2.0 from `LICENSES/Apache-2.0.txt` and from this table.
- No `NOTICE` file: Apache-2.0 §4(d) only requires one when the work itself carries notices to
  propagate, and this work does not.

## 7. Open questions for the founder

1. **Publish now or after the first partner?** The licence question is settled, so the remaining
   question is support surface: a public repo means issues and security reports months before there is
   revenue to pay for them. Recommendation: publish the SDK and the docs first, then the App Harness repo
   once a partner asks to self-host — which is exactly the moment the source becomes a sales asset.
2. **Does the demo app stay in this repo?** It is Apache-2.0 and it is the best integration example;
   the counter-argument is that it hands a competitor a head start. Resolution this doc assumes:
   **keep it here, Apache-2.0** — a demo nobody may copy is a screenshot.

## 8. What this does not decide

Nothing here changes code behaviour, the offering text, or the stage map. #74 stays a stage-0 decision
in [`OFFERING_STAGES.md`](OFFERING_STAGES.md) until it is signed off; if the founder changes the split,
only the table in §3 and the files named in §6 move.
