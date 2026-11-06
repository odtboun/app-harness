# The Backend for Apps with AI Features and Agents

> Working single-pager — brainstorming artifact, iterate freely.

## Run it (the working sandbox)

```bash
make dev     # native sandbox: Postgres + MinIO(S3) + migrations + demo apps + API + worker
make ios     # Expo dev server + iOS simulator (Android: make android)
make e2e     # 37 acceptance checks: kill/restart, retry/backoff, stream reconnect, isolation
make doctor  # what is wired, what is mocked
```

Optional prod-shaped path (containers, AWS emulator instead of MinIO):

```bash
make up      # api + worker + postgres + floci(AWS) + signal sink, all in Docker
make keys    # point the Expo app at the containerised sandbox
make down
```

Both paths serve `:8080`; run one at a time. The Docker path uses **colima** (no Docker Desktop
needed); `make up` starts it if it isn't running, and `brew services start colima` makes it persist
across reboots. `node e2e/docker-smoke.mjs` proves the container path,
including killing the worker *container* mid-job and resuming.

- **What is built and what it proves:** [`docs/MVP_SCOPE.md`](docs/MVP_SCOPE.md)
- **How it is built (durability, isolation, DDIA properties):** [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md)
- **What a sellable v1 needs:** [`docs/V1_PLAN.md`](docs/V1_PLAN.md)
- **The local cloud, mapped to prod:** same doc, "Local → AWS mapping"

Live model calls need `OPENROUTER_API_KEY` / `FAL_KEY` in `.env`; without them the runtime uses a
deterministic mock provider over the exact same streaming, journaling, cost, and artifact paths.

---

## One line
We are the server every mobile app with AI features or an agent is forced to build: it protects your keys, runs your AI jobs and agents, isolates each user's data, survives every restart — and, because we run that execution, it's also your cleanest source of conversion signals for ad platforms.

## What we are (and are not)
- We are the **server-side execution layer** for AI work in mobile apps — one-shot calls, streaming assistants, durable media jobs, and autonomous agents — with per-user isolation, billing, and a revenue-aligned ad-ROI signal layer, one SDK across a whole portfolio.
- We run on proven durable-execution primitives; we do **not** re-invent them, we productize them for mobile.
- We are **not** a chatbot backend, not a framework, not a harness, not a generic BaaS, and **not a marketing-measurement platform (MMP)**. The differentiators that make us a company: durable execution, provable isolation, billing, mobile-specific latency, hybrid on-device routing, and high-fidelity server-side conversion signals. The thin stuff (plain proxy / token resale / standalone attribution) is how we die — never lead with it.

## Problem
An AI app **cannot ship** without a server-side gateway — put the model keys or the logic on the client and users extract the keys in a day and bypass the app. So every such app hand-builds that gateway on generic cloud (Vercel/Railway/fly.io), which isn't built for it: restarts silently wipe memory and mid-task state, nothing isolates one user's data from another's, and memory/retry/recovery/multi-tenancy are all hand-written. It's a backend project every AI app is forced to own — and none of them want to.

## Solution
One SDK + dashboard = the server an AI app needs anyway, with everything on top:
- **Key protection** — keys never touch the client; execution runs server-side.
- **Durable job/agent engine** — multi-step work keeps its state and keeps running even when the user closes the app, the phone drops, or the backend restarts. No lost threads, no repeated side effects.
- **Per-user isolation with proof** — partitioned memory + scoped tools + audited action log; you can demonstrate user A's data was never touched by user B's run.
- **Chat, streaming, scheduling, webhooks** — a feature in minutes, not a backend project.
- **Hybrid on-device routing** — simple tasks run on-device (near-free, private, prompts stay on the phone); complex/multi-step work runs on our runtime.
- **Design surface** — models from any provider (BYOK supported), guardrails + access control per app via dashboard / MCP / CLI, config generated for you.

## The mobile-only differentiator: ad-ROI conversion signals
This is what makes the mobile-only angle *commercially* sharp, not just technically sharp — it ties the platform to our customers' revenue, not just their infra cost.

**Why it matters.** Mobile attribution is broken right now: Apple's ATT cut the device-level signal attribution used to rely on, so client-side conversion data on iOS is degraded. **Server-side events don't depend on ATT** (they use hashed email/phone). And we're the server — we run the agent's actual execution, so we're the highest-fidelity source of "did this user genuinely use it and convert" that an app has. A proxy or generic cloud doesn't see that; we do.

**The two claims, kept clean:**
- **Claim A (the strong one) — the platform is your conversion-signal layer.** It natively emits high-fidelity, server-side conversion events (first task completed, retention milestone, subscription start — defined per app) to Meta Conversions API / App Events and Google/Firebase, with SKAN postbacks where relevant. Legitimate, valuable, buildable.
- **Claim B — agent behavior informed by signals.** Keep it on the clean side: **cost-per-conversion optimization** (route a cheaper model to a low-intent cohort so spend-per-conversion drops) and **personalization by acquisition source** (different onboarding tone per source). Never frame it as fabricating or adjusting events to game an ad platform — that's a banned-ad-account liability. Real optimization improves signal fidelity and cost-efficiency; event manipulation is a fast lane to disaster.

**What the agent makes possible on top of raw attribution:**
- **Fraud signal** — because the agent sees real engagement, it can flag bot / empty-copy install traffic that shallow click data can't. Studios pay real money to kill that.
- **Revenue, not clicks** — bridge conversion events to subscription/webhook data so "conversion" means revenue, which is the number studios actually optimize.
- **Cost-per-conversion** — combining on-device routing + model routing per cohort so less money is spent on non-converting users.

**Strategic effect:** switching off the platform means losing your attribution and live-funnel. That's real switching cost — it's the layer most likely to turn "feature" into "company" over time.

**Guardrails (do not cross):**
- This is a *feature of the AI backend*, sold to the app builder we already sell to. It is **not** a standalone MMP and we do not go after CMOs/growth marketers or compete with AppsFlyer / Adjust / Branch / Kochava.
- Compliance mesh is real: Meta CAPI needs Business Manager setup, **event dedup** (if a client SDK also fires events you double-count and *hurt* optimization), event matching, and data-handling minima. Get dedup right or the "ROI boost" becomes a downgrade.
- **Design the hooks now, ship them later.** Enterprise-grade CAPI integration isn't month-one — but the server-side event + model-routing-signal layer must be first-class architecture from the start, so adding integrator code later is easy instead of a retrofit.

## The app-type spectrum (how much each group benefits)

| Tier | App type | Real examples | Benefit | What we give them |
|---|---|---|---|---|
| 1 | One-shot utility / single-call | plant ID, photo cutout, background remover, quick TTS, tattoo/home render | **Low** (real, not huge) | Key protection, per-user quotas + billing, one endpoint, on-device routing so simple tasks are near-free and prompts don't leave the device. Cheap entry tier. |
| 2 | Chat / assistant | Nova (multi-model, image/video, custom bots), Chat & Ask AI, Learna, Nerd AI, Note AI, Wiser, Live AI Translate, companions | **Moderate–high** | Streaming + low time-to-first-token, per-user persistent memory/sessions, cost routing (cheap model for easy, smart for hard), guardrails/moderation, isolation between users, conversion-signal hooks. High volume behind a subscription. |
| 3 | Async / job-based generative media | AI Video / Livensa (video), MyTunes / Music AI (music, voice clone), ReShoot (conversational image edit), DaVinci, FaceDance, editors | **High — the sweet spot for these studios** | Durable job engine that survives restarts/scale-down and finishes multi-step generation after the user leaves (their #1 failure today). Webhook/callback completion. Multi-step pipelines (reason → generate → eval → upscale) keep partial state. Per-user quota + job billing. Warm pools + streaming progress so time-to-first-visual feels instant. Cost routing for sub-steps. |
| 4 | Agentic act-on-your-behalf | scheduling/bookings/errands assistants, background watchers, habit coaches, a unified assistant drifting agentic (Nova) | **Greatest — flagship wedge** | Durability across app-close and phone-drop, per-user isolated memory + tools, audit log, human-in-loop confirmation, scheduled/recurring runs. |
| 5 | Multi-user collaborative / role-scoped | team/CRM tools, shared workspaces, per-permission agents | **High but harder** | Org + user-level isolation, role-based guardrails, audit. Highest ACV — sell later. |

**Reading it straight:** tiers 3–5 are where we're irreplaceable and lead the sale. Tiers 1–2 are where studios have volume and the account-level pitch spans the whole portfolio — entry tier and volume, not the reason they sign. Tier 5 is explicitly **later**, not an early target — it gets none of the ad-ROI story.

## Why the studio is the perfect customer
Turkish AI studios already run on **shared central infrastructure**: HubX is literally a "network of autonomous in-house studios with shared infrastructure at the center," Codeway centralizes subscription infra (Adapty) across 60+ apps, Feraset touts a unified data layer. A single backend vendor spanning a portfolio is exactly how they buy — so the pitch is account-level, not app-level:
- One SDK, every current and future app.
- A new app ships in days, not one backend project each.
- Central quotas, billing, and guardrails per app and per plan.
- Value compounds: a video renderer (tier 3) justifies the platform; their chat apps (tier 2) ride on it with no marginal work; the signal layer spans it all and ties it to their ad ROI.

These studios are also ad-machine businesses (Codeway runs 6,000+ TikTok ads a month) — so a layer that improves attribution accuracy and cost-per-conversion speaks to their actual revenue, not just their back-end cost.

## Who we target (precise)
**Consumer mobile apps with genuinely server-side AI features/agents AND real paid acquisition and a conversion funnel.** Not any consumer app (a game or dating app with no server-side AI gets none of the durable/agent/isolation value and only a thin attribution reason). Not any AI app either (one without paid acquisition gets no ROI value). **The overlap — AI apps that spend money to acquire users and convert them to revenue — is where all four value props land at once.**
- **Studios (primary account target)** — Feraset → HUBX/Codeway once mature. Can justify a platform fee across a portfolio today; ROI value scales with their ad spend.
- **Growth indies** — AI-native single-app makers running paid UA; first money via OSS/Twitter; smaller absolute ROI but easier to sell to.
- Platform deals later, once the runtime is proven (Replit-style = endorses the layer exists, not a near-term customer).

## Why now
1. Assistant + generative-media apps that *do* things are mainstream — the "chatbot in an app" era is ending.
2. Model APIs commoditized → the battleground moved to the runtime/backend layer we sit on.
3. Durable-execution primitives matured (open source); the framework wave is collapsing (BaseAI/Langbase publicly killed their own framework: "frameworks are blockers"). A productized primitive has a clean lane.
4. Mobile attribution is broken under ATT → server-side conversion signals are newly valuable, and only a runtime that runs the app's AI execution can provide them natively.

## Business model
Platform fee on protected users / active agents, plus usage. **Not** token resale (zero margin, undercut by model vendors). Secure volume/commitment pricing with providers so margin is real. Hybrid on-device routing cuts the user's paid call volume, which we price as part of the value. The signal layer strengthens the platform fee (it's revenue-adjacent, hard to unbundle).

## Why we win (moats)
1. **Forced purchase** — an AI app can't ship without a server gateway; we productize the need, not create it.
2. **Durable execution + provable isolation, mobile-tuned** — painful to DIY, nobody productizes it for app teams.
3. **Distribution** — OSS core (free local test, login-gated deploy) → Twitter → whoever. Plus agent/media templates (the compounding layer) that make us the default, not a manual option.
4. **Revenue-aligned switching cost** — we're the highest-fidelity server-side conversion-signal source for mobile AI apps; dropping us means losing attribution + live-funnel. That's the layer most likely to turn feature → company.

## Strategic core (feature → company)
Day one: the enforced component every AI app needs. Day two: the standard they build on. Escape from "feature, not company" = **templates (agents + media pipelines) + per-agent/per-user pricing + ecosystem + the signal layer as switching-cost**. The Vercel-templates / Shopify-themes / Stripe-moves-up play. Commit from the start.

## Distribution funnel (first 100 customers)
OSS core ships month one → flagship demo ("app closed, agent finished the job, per-user state intact, here's the audit log; and here's the clean conversion signal it produced") → 5–10 paying design partners → studios after real load. No paid acquisition until the wedge is proven.

## Biggest risks (honest)
1. Market smaller than assumed → size against the durable/async wedge on AI apps with paid acquisition, not "all AI apps."
2. Big-co copy (OpenAI/Anthropic/Supabase) before we own distribution → OSS community + templates + switching costs (incl. the signal layer).
3. Our own isolation quality — a leak kills the company → audit log + provable boundaries are a product feature, not marketing.
4. Signal/compliance misstep — double-counted events or "optimized" attribution that invites ad-account bans → dedup + event-matching done right, and the clean frame of "fidelity + cost-efficiency," never event fabrication.

## The 60-second spoken pitch (investor/accelerator)
> "Every mobile app with an AI agent is forced to build a server — you can't put your model keys or agent logic on the client, or users extract the keys in a day. So every agentic app hand-builds a gateway on generic cloud, where a restart silently wipes the agent's memory and nothing keeps one user's data out of another's.
> We're the backend for apps with agents. One SDK and a dashboard give you the server you'd build anyway, with everything on top: keys protected server-side, an agent that keeps working and keeps its memory even when the user closes the app, per-user isolation with an audit log you can actually show someone, plus streaming, scheduling, and webhooks.
> And because we run that execution, we're also the cleanest source of conversion signals your ad platform can get — so the app's attribution stays accurate even after Apple killed mobile attribution. Teams hand-roll this on Vercel and Railway and it dies on every redeploy. We productize the one server they're forced to have — and make it tie straight to their ad ROI."

---

# CUSTOMER: APP COMPANY / STUDIO WITH MULTIPLE APPS

## 60-second pitch
> "Let me show you how your apps handle AI today. Every app with any AI feature — a chat, a photo editor, a video generator — has to run those calls on a server, because the moment you put the keys or the logic on the phone, users extract them within a day. So every one of your apps hand-builds its own pipeline. That's fragile: the long video renders that need minutes of work fail or grey-screen when the backend breathes wrong, each user's data isn't cleanly isolated, and every app team is rebuilding the same machinery.
> We're the backend for all of them — one platform, one SDK, your whole portfolio. Key protection, streaming assistants with per-user memory, a durable job engine that finishes multi-step generations even after the user closes the app, per-user isolation you can audit, plus quotas and billing per app and per plan. Any model, guardrails set per app.
> And here's what makes it hard to ignore: since we run the AI execution, we're your highest-fidelity source of conversion signals — clean server-side events to Meta and Google that don't depend on Apple's tracking. You get accurate attribution and better cost-per-conversion under ATT, because we see who actually uses the agent and converts, not just who clicks.
> It's built for the way you already work — like the subscription infrastructure you've centralized, this centralizes your AI execution and your conversion signal. A new app goes live in days instead of a backend project each time. You pay per protected user, not per token. The demo that sells it: the video render and the background agent that used to fail now finish reliably, keep every user's memory, are all audited — and the conversion event lands server-side so your ad account sees it."

## Customer Q&A

**1. "Each of our apps is different — video, chat, photo. Does one platform actually fit all of them?"**
Paths, not apps. Everything you build is one of three shapes: a quick one-shot call (filter, plant ID), a streamed conversation with memory (assistant, tutor), or a long-running multi-step job (video, music, an agent that acts). One runtime handles all three with the same per-user isolation, quotas, and billing, so the whole catalog runs on one SDK. Cross-app consistency is exactly what your shared-infra model wants.

**2. "We already have a backend / some apps use serverless. Why migrate?"**
You don't migrate everything at once. Plug us in on the app that hurts most — usually the long-running render or agent that's failing — feel the difference, then spread one SDK across the catalog. We win the painful job today, the whole portfolio tomorrow.

**3. "What does this cost compared to what we pay cloud providers now?"**
You pay per protected user + usage, not per token — cost scales with value captured, not with whatever model you call. Hybrid on-device routing moves simple tasks off paid inference entirely (the same reason Feraset built expo-ai-kit), cutting your call volume. We also hold volume/commitment pricing from providers, so we're not a markup on list price.

**4. "We negotiated our own model deals / want our own keys."**
BYOK is supported — bring your provider keys and your negotiated rates, we run on top. Our keys option is the faster path when you don't have deals yet.

**5. "Latency is everything for us — a photo-edit app lives or dies on it."**
Agreed, and we don't chase raw milliseconds you'll never win sitting between the client and a model. We win on perceived latency: streaming + warm resumption so output starts feeling present within a moment of the tap, plus warm pools for the common interactive paths (no cold spin-up for the user). For long runs, live progress streaming is the whole UX.

**6. "Video generation is expensive and slow. Why is your job engine better than a queue?"**
A queue drops work on restart, kills state on redeploy, and gives you no recovery — that's the grey-screen failure. Ours is durable: each step is journaled, so a render mid-way through a multi-step pipeline (reason → generate → eval → upscale) resumes exactly where it left off, never repeats a side effect, and completes even if the backend restarts or the user closes the app. That's the difference between a queue you babysit and a job that just finishes.

**7. "How do you isolate users? Be direct — this is a security question."**
Each user gets a partitioned memory and a scoped toolset, and every agent action is written to an audited ledger. Isolation is a product feature with a proof, not a claim: you can query the ledger and demonstrate user A's agent never touched user B's data. For compliance, user data can be regionalized, we sign DPAs, and a single-tenant (BYOC-style) deploy is available so workloads and data stay in your cloud.

**8. "What happens if you go down?"**
We operate at production SLAs, and running jobs are recoverable by design — durable execution means an outage doesn't lose a job or double-run it. The platform's reliability is the product, not a promise.

**9. "How fast can we integrate across multiple apps, given our existing infra?"**
One SDK; the first app (usually the painful one) integrates in hours-to-a-day. Guardrails, models, and quota live in the dashboard/MCP/CLI so other app teams configure instead of re-implement. We slot into whatever you already centralize — a runtime layer, not a rewrite of your stack.

**10. "Can we test it before we commit anything?"**
Yes — that's the point of the OSS core. Free, runs locally, and you can build and test a real feature before paying a cent. Production deploy is what's gated to paid plans, so you de-risk the tech before you de-risk the budget.

**11. "Attribution sounds like marketing tooling. Isn't that your thing now?"**
No. We're an AI backend, not a measurement platform. We don't compete with AppsFlyer/Adjust/Branch on attribution tooling or dashboards. What we add is something those tools can't get: because we run your agent's actual execution server-side, we know when a user genuinely engaged and converted — and we feed that as clean server-side events to *your* existing ad accounts with proper dedup. You keep using whatever measurement stack you have; we just make its signal more accurate and cheaper to act on.

**12. "How does this actually improve our ad ROI, concretely?"**
Three ways, all from the same server-side execution: (1) accurate conversion events that don't depend on ATT, so the ad platform optimizes on real behavior instead of broken signal; (2) cost-per-conversion control — route a cheaper model to low-intent cohorts so your spend per converting user drops, and on-device routing keeps simple sessions near-free; (3) fraud signal — because the agent sees genuine engagement, we can flag empty/bot install traffic that shallow clicks can't. We don't fabricate events to game the platform — that's how ad accounts die. We give the platform truer signals and spend less on users who never convert.

---

## Refinements this session surfaced
- **Breadth, carefully:** platform serves the whole spectrum (one-shot → media jobs → agents), but the **sales wedge stays tiers 3–5** (durable jobs + agents) so we don't dilute into generic AI-backend territory. Tiers 1–2 ride on the account for volume, not as the reason to sign.
- **Added hybrid on-device routing** — simple AI tasks run on-device (near-free, private, prompts stay on the phone); complex/multi-step work runs on our runtime. Directly answers studios' cost concern (Feraset built exactly this) and turns "cost" from a discount into a feature.
- **The studio is the account, not the app.** A single platform fee across a whole portfolio matches how HubX/Codeway already centralize infra. Sell the portfolio, not a single app.
- **BYOK added** — removes the "we have our own model deals" objection and makes us the layer beneath whatever models they negotiate.
- **Durable-job engine promoted to first-class, equal to agents** — media studios (the revenue) care that renders finish; agents are the future hero. Both run on the same engine.
- **Ad-ROI conversion signals added as a first-class differentiator and a fourth moat** — server-side conversion events (Meta/Google/SKAN), cleanly framed; design the signal + model-routing hooks into the architecture now, ship the enterprise integrators later.
- **Targeting made precise.** The customer is consumer mobile apps **with server-side AI features AND paid acquisition + a conversion funnel** — studios first, growth indies second, B2B/collaborative later. Not existing "any consumer app," and not any AI app.
- **Guardrail added:** we are the signal layer *of the AI backend*, never a standalone MMP — no competing with AppsFlyer/Adjust/Branch, no marketing-team buyers, no event fabrication. Signal fidelity + cost-efficiency only.