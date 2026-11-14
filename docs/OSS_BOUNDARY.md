# OSS boundary — what is free and what is paid

> **Status: proposed, not published. Nothing here takes effect until the founder signs off and the
> repo is made public.** The files exist so the decision is concrete and reviewable, not so it is
> announced. Implements item **#74** of [`OFFERING.md`](OFFERING.md): *"OSS core — free local build and
> test; production deploy is what's paid."*

---

## 1. The decision, in one paragraph

The **adoption surface is Apache-2.0**: both SDKs, the demo app, the docs, and the acceptance suite.
They are what a customer embeds in their app and reads on the way in, and none of them is worth
anything without the runtime behind it. The **runtime is source-available under BSL 1.1** — you can
read it, build it, run the full local stack, run the acceptance suite and evaluate it for as long as
you like, free; the moment it serves a real user of a real app, it is a paid deployment. Four years
after a given version ships (and no later than **2030-11-08** for the current release) that version
converts to Apache-2.0 automatically. The source is never withheld; only commercial production use is
reserved.

Two licenses, one repo, split by path — not by feature flag, so there is nothing to argue about later.

| Half | Paths | License | The sentence it implements |
|---|---|---|---|
| What people adopt | `packages/sdk`, `packages/sdk-swift`, `apps/demo-mobile`, `docs/`, `e2e/` | **Apache-2.0** | "free local build and test" |
| What people run | `crates/`, `compose.yaml`, `Dockerfile`, `Makefile`, `scripts/`, `infra/`, `.github/` | **BSL 1.1**, non-production use free | "production deploy is what's paid" |

## 2. Why BSL 1.1 and not AGPL

AGPL is the wrong instrument here, and it is the obvious one, so it is worth saying why out loud:
AGPL does not prevent a competitor from hosting this commercially — it only obliges them to publish
their modifications while they do it. A rival cloud could take the runtime, sell "managed leftspin"
to the same studios we are selling to, publish the diff, and be fully compliant. That is precisely
the outcome the license exists to prevent, and AGPL permits it. BSL 1.1 instead reserves commercial
production use to the Licensor and grants everything else, which is a literal restatement of the
offering sentence: local build and test are free, production deploy is paid. It also has a fixed
expiry — every version becomes Apache-2.0 on the Change Date — so the restriction is bounded and the
"we will open it up" promise is enforceable rather than a blog post. Precedent that this is normal
for infrastructure: CockroachDB, Sentry, MariaDB, HashiCorp (pre-BUSL), and Redis all ship BSL or
FSL for exactly this shape of product.

The cost is honest: BSL is **not** an OSI-approved open-source license, and we should never call it
one in a README, a store listing, or a sales deck. "Source-available, converts to Apache-2.0" is the
accurate phrase.

## 3. Path by path

| Path | License | Why |
|---|---|---|
| `packages/sdk/` (TypeScript) | Apache-2.0 | Customers embed it in their app and ship it to app stores. A copyleft or source-available license on a client library would poison adoption and every legal review. Marked `"license": "Apache-2.0"` in `package.json`, so npm and scanners see it. |
| `packages/sdk-swift/` | Apache-2.0 | Same reasoning; it is the iOS integration surface. **Not marked in `Package.swift`** — SwiftPM has no license field — so it inherits Apache-2.0 from `LICENSES/Apache-2.0.txt` and from this table. |
| `apps/demo-mobile/` | Apache-2.0 | It is the reference integration customers copy when their own app is empty. If it were BSL, the first thing a new customer does (copy the demo) would be a licensing question. Marked in `package.json`. |
| `docs/` | Apache-2.0 | Sales and adoption surface; quotes SDK code and API shapes. Documentation under a source-available license is friction with no upside. |
| `e2e/` | Apache-2.0 | The acceptance suite is the written-down contract: "does my deployment behave correctly?" A customer must be able to run it against their own deployment and fork. Trade-off accepted: a competitor can reuse the suite as a spec — it is worth more as proof to customers than it is as a secret. |
| `crates/` (the Rust service) | BSL 1.1 | This *is* the product. Free to build and run locally; paid to serve users. |
| `crates/agentos/migrations/` | BSL 1.1 | The schema is the runtime's data model (journal, ledger, RLS). Ships under the runtime license, not the Apache grant — it is the shape of the paid thing. |
| `compose.yaml` | BSL 1.1 | A deployable topology of the licensed work, not a generic dev convenience. |
| `Dockerfile` | BSL 1.1 | Builds the runtime image; the image is what a production deployment runs. |
| `scripts/` | BSL 1.1 | Dev/CI scripts that boot and drive the runtime (`dev.sh`, `worker.sh`, `ci.sh`, `leftspin`). Free to use locally under the Additional Use Grant. |
| `Makefile` | BSL 1.1 | The single entrypoint that builds and runs the licensed work (`make dev`, `make e2e`). |
| `infra/`, `.github/` | BSL 1.1 | Placeholder for deployment IaC and CI config — deployment infrastructure for the runtime. |
| `LICENSE` (root) | BSL 1.1 text | The default for anything not listed as Apache-2.0 above. |
| `LICENSES/Apache-2.0.txt` | Apache-2.0 text | The full text granting the Apache-2.0 rows in this table. |

Rule of thumb for anything added later: **if a customer would put it in their app, their build, or
their reading list, Apache-2.0; if it is how we run the service, BSL.** New `examples/` directories
follow the SDK. New service code under `crates/` follows the runtime.

### The harness is a separate artefact, and it is MIT

`@leftspin/harness` does not live in this repo and is not covered by either licence above. It is
`odtboun/leftspin-harness`, **MIT**, and that is deliberate: the OSS boundary in this document exists to
reserve *running the service commercially*, and the harness never runs a service. It is a library a
customer imports into their own process, with no account, no runtime and no network requirement — the
same category as the SDKs, so MIT rather than Apache-2.0 costs nothing and removes one legal review from
the adoption path.

| Artefact | Repo | Licence | Why |
|---|---|---|---|
| `@leftspin/harness` (library + CLI) | `odtboun/leftspin-harness` | **MIT** | imported into a customer's backend; maximal adoption, no service surface |
| Runtime (`crates/`, images, migrations) | this repo | BSL 1.1 → Apache-2.0 on the Change Date | this *is* the paid deployment |
| SDKs, demo app, docs, `e2e/` | this repo | Apache-2.0 | what a customer embeds and reads |

The contract between the two repos is not a licence question: it is
[`HARNESS_RUNTIME_CONTRACT.md`](HARNESS_RUNTIME_CONTRACT.md). Note that "harness" now means one thing —
the `@leftspin/harness` package — so this document no longer uses the word for `scripts/`.

## 4. What a customer may do today, without paying or asking

- Clone the repo, read all of it, and build it.
- Run the whole local stack — `make setup`, `make dev`, `make e2e`, `make ios` — indefinitely, on their
  own machine, with real Postgres and MinIO.
- Modify it, fork it, and keep the fork private or publish it.
- Evaluate it against their own app in a development or staging environment that serves **no real
  end users**, for as long as the evaluation takes. No time limit, no account, no key.
- Run internal demos for their team or their client, non-commercially.
- Ship both SDKs and the demo app inside a commercial app, under Apache-2.0, with no obligation to us.

## 5. What needs a commercial license

- **Production traffic.** Any deployment serving real users of a real app — including a free app, a
  beta with 20 testers from the store, and a staging environment fed by real users.
- **Managed hosting for third parties.** Running the runtime on behalf of other companies, whether
  white-labelled or not.
- **Reselling or bundling as a product.** Including the runtime in something the customer sells, or
  offering it as part of an agency retainer where the runtime is the deliverable.
- **Removing the license notice**, or shipping a modified runtime without the BSL notice on it.

Where the line gets fuzzy, the test is *who is on the other end of the request*, not which hostname it
runs on: a laptop serving the developer is non-production; a cloud VM serving their users is
production, even if it has no domain name yet.

## 6. Mechanics — what actually changed

- `LICENSE` (repo root) — BSL 1.1, Licensor "Omer Demirtas (leftspin)", Change Date `2030-11-08`,
  Change License Apache-2.0, Additional Use Grant limited to non-production use.
  BSL applies per version, so the Change Date is a property of *this* release: a materially new
  version should carry its own Change Date (roughly four years out) by editing the parameters block
  and nothing else. Left at a single fixed date, a version shipped in 2030 would convert almost
  immediately.
- `LICENSES/Apache-2.0.txt` — canonical Apache License 2.0 text, unmodified.
- `packages/sdk/package.json` — `"license": "Apache-2.0"`.
- `apps/demo-mobile/package.json` — `"license": "Apache-2.0"`.
- `packages/sdk-swift/Package.swift` — **deliberately untouched**; SwiftPM has no license field, and
  the package inherits Apache-2.0 from `LICENSES/Apache-2.0.txt`.
- `Cargo.toml` (workspace root) — **not modified**: the file has no `[workspace.package]` table, so
  there is nowhere for `license = "BUSL-1.1"` to go without restructuring the workspace. When that
  table is added, the crate should declare `license = "BUSL-1.1"` and `license-file = "LICENSE"`.

## 7. Open questions for the founder

1. **Apache-2.0 or MIT for the SDKs?** Apache-2.0 adds an explicit patent grant and a
   trademark clause, which is the safer default for something a company embeds and a legal team
   reads; MIT is shorter and more familiar to mobile developers. Recommendation: **Apache-2.0**, and
   keep it consistent across TS and Swift. The BSL change license is Apache-2.0 either way, so this
   is the only place the choice appears.
2. **Does the demo app ship under the runtime license instead?** Right now `apps/demo-mobile` is
   Apache-2.0 so copying it is frictionless. The counter-argument is that it is a working example of
   the product's best integration, and MIT-style copying hands a competitor a head start. Resolution
   this doc assumes: **Apache-2.0** — the demo's value is that people copy it; a demo nobody may copy
   is a screenshot.
3. **Publish the repo at all before the first partner?** Recommendation: **publish the SDK packages
   only** (npm + the Swift package, plus `docs/`), and keep the runtime repo private until the first
   paid contract is signed. The BSL file is a promise, and a public runtime repo turns that promise
   into a support surface — issues, forks, "why won't it build on my M1", security reports — months
   before there is revenue to pay for any of it. The cost of waiting is near zero, because no customer
   needs the runtime source to evaluate: the SDKs and the docs are the evaluation surface. Revisit
   when a partner asks to self-host, which is the moment the source becomes a sales asset.

## 8. What this does not decide

Nothing here changes code, the offering text, or the stage map. #74 stays a stage-0 decision in
[`OFFERING_STAGES.md`](OFFERING_STAGES.md) until it is signed off; if the founder changes the
split, only the table in §3 and the parameters block of `LICENSE` move.
