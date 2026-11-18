/**
 * LeftspinClient mobile SDK.
 *
 * The device only ever holds a publishable key + a short-lived user token. Provider
 * keys, prompts, guardrails, and job logic live server-side, which is the point:
 * a key extracted from an IPA buys nothing.
 *
 * Streaming uses fetch + ReadableStream (works in React Native via `expo/fetch`
 * and in Node 18+). Pass your own fetch implementation if the platform needs one.
 */

export type Json = any;

export interface ClientOptions {
  baseUrl: string;
  appKey: string;
  /** Defaults to global fetch. React Native: pass `expo/fetch` for streaming. */
  fetchImpl?: typeof fetch;
}

export interface SessionInfo {
  token: string;
  expiresAt: number;
  user: { id: string; externalId: string };
  app: { id: string; name: string; slug: string; branding?: Json; models?: Json; limits?: Json };
  runtime: {
    llmProvider: string;
    mediaProvider: string;
    liveLlm: boolean;
    liveMedia: boolean;
  };
}

export interface RunSummary {
  id: string;
  workflow: string;
  status: RunStatus;
  input?: Json;
  output?: Json;
  error?: string | null;
  waitingOn?: Json | null;
  attempts?: number;
  costMicros?: number;
  createdAt?: string;
  finishedAt?: string | null;
}

export type RunStatus = "queued" | "running" | "waiting" | "completed" | "failed" | "canceled";

export interface RunEvent {
  seq: number;
  type: string;
  data: Json;
  raw: string;
}

export interface Artifact {
  id: string;
  url?: string;
  kind?: string;
  contentType?: string;
  size?: number;
  meta?: Json;
}

export interface Approval {
  id: string;
  step: string;
  status: "pending" | "approved" | "rejected" | "expired";
  payload: Json;
}

export class LeftspinError extends Error {
  code: string;
  status: number;
  constructor(status: number, code: string, message: string) {
    super(message);
    this.name = "LeftspinError";
    this.status = status;
    this.code = code;
  }
}

function snakeToCamel(obj: Json): Json {
  if (Array.isArray(obj)) return obj.map(snakeToCamel);
  if (obj && typeof obj === "object") {
    const out: Json = {};
    for (const [k, v] of Object.entries(obj)) {
      const key = k.replace(/_([a-z])/g, (_, c) => c.toUpperCase());
      out[key] = snakeToCamel(v);
    }
    return out;
  }
  return obj;
}

/** Minimal SSE frame parser shared by web/Node/React Native streams. */
function createSseParser(onEvent: (e: RunEvent) => void) {
  let buffer = "";
  return (chunk: string) => {
    buffer += chunk.replace(/\r\n/g, "\n");
    let idx: number;
    while ((idx = buffer.indexOf("\n\n")) !== -1) {
      const frame = buffer.slice(0, idx);
      buffer = buffer.slice(idx + 2);
      let id = 0;
      let type = "message";
      let data = "";
      for (const line of frame.split("\n")) {
        if (line.startsWith("id:")) id = parseInt(line.slice(3).trim(), 10) || 0;
        else if (line.startsWith("event:")) type = line.slice(6).trim();
        else if (line.startsWith("data:")) data += line.slice(5).trim();
      }
      let parsed: Json = {};
      try {
        parsed = data ? JSON.parse(data) : {};
      } catch {
        parsed = { text: data };
      }
      onEvent({ seq: id, type, data: parsed, raw: frame });
    }
  };
}

export class LeftspinClient {
  readonly baseUrl: string;
  readonly appKey: string;
  private fetchImpl: typeof fetch;

  constructor(options: ClientOptions) {
    this.baseUrl = options.baseUrl.replace(/\/$/, "");
    this.appKey = options.appKey;
    this.fetchImpl = options.fetchImpl ?? fetch;
  }

  /**
   * Exchange the publishable key for a short-lived user token.
   * `signature` (HMAC of `${externalUserId}|${timestamp}` with the app secret) is
   * what production apps should send; it is optional in the sandbox.
   */
  async session(
    externalUserId: string,
    options: { meta?: Json; signature?: string; timestamp?: number } = {}
  ): Promise<Session> {
    const res = await this.fetchImpl(`${this.baseUrl}/v1/session`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        app_key: this.appKey,
        external_user_id: externalUserId,
        meta: options.meta ?? {},
        signature: options.signature,
        timestamp: options.timestamp,
      }),
    });
    const body = await this.parse(res);
    return new Session(this, {
      token: body.token,
      expiresAt: body.expires_at,
      user: { id: body.user.id, externalId: body.user.external_id },
      app: body.app,
      runtime: {
        llmProvider: body.runtime.llm_provider,
        mediaProvider: body.runtime.media_provider,
        liveLlm: body.runtime.live_llm,
        liveMedia: body.runtime.live_media,
      },
    });
  }

  /** @internal */
  async parse(res: Response): Promise<Json> {
    const text = await res.text();
    let json: Json = {};
    try {
      json = text ? JSON.parse(text) : {};
    } catch {
      throw new LeftspinError(res.status, "bad_response", text.slice(0, 200));
    }
    if (!res.ok) {
      const err = json?.error ?? {};
      throw new LeftspinError(res.status, err.code ?? "error", err.message ?? "request failed");
    }
    return snakeToCamel(json);
  }

  /** @internal */
  get fetchFn(): typeof fetch {
    return this.fetchImpl;
  }
}

export class Session {
  private client: LeftspinClient;
  readonly token: string;
  readonly expiresAt: number;
  readonly user: { id: string; externalId: string };
  readonly app: SessionInfo["app"];
  readonly runtime: SessionInfo["runtime"];

  constructor(client: LeftspinClient, info: SessionInfo) {
    this.client = client;
    this.token = info.token;
    this.expiresAt = info.expiresAt;
    this.user = info.user;
    this.app = info.app;
    this.runtime = info.runtime;
  }

  get baseUrl(): string {
    return this.client.baseUrl;
  }

  private headers(extra: Record<string, string> = {}): Record<string, string> {
    return { authorization: `Bearer ${this.token}`, "content-type": "application/json", ...extra };
  }

  private async call(method: string, path: string, body?: Json): Promise<Json> {
    const res = await this.client.fetchFn(`${this.baseUrl}${path}`, {
      method,
      headers: this.headers(),
      body: body === undefined ? undefined : JSON.stringify(body),
    });
    return this.client.parse(res);
  }

  // ── runs ──────────────────────────────────────────────────────────────────
  async createRun(
    workflow: "chat" | "studio_job" | "subscription_audit",
    input: Json,
    options: { idempotencyKey?: string; clientContext?: Json; scheduleAt?: string | Date } = {}
  ): Promise<{ runId: string; status: RunStatus; streamUrl: string }> {
    return this.call("POST", "/v1/runs", {
      workflow,
      input,
      idempotency_key: options.idempotencyKey,
      client_context: options.clientContext ?? {},
      schedule_at:
        options.scheduleAt instanceof Date
          ? options.scheduleAt.toISOString()
          : options.scheduleAt,
    });
  }

  async listRuns(): Promise<RunSummary[]> {
    const res = await this.call("GET", "/v1/runs");
    return res.runs ?? [];
  }

  async getRun(
    runId: string
  ): Promise<{
    run: RunSummary;
    steps: { name: string; status: string; attempt: number; error?: string | null }[];
    approvals: Approval[];
    artifacts: Artifact[];
    sideEffects: {
      kind: string;
      status: string;
      idempotencyKey: string;
      result: Json;
      createdAt: string;
    }[];
  }> {
    return this.call("GET", `/v1/runs/${runId}`);
  }

  async approve(runId: string, approvalId: string, decision: "approve" | "reject", note?: string) {
    return this.call("POST", `/v1/runs/${runId}/approve`, {
      approval_id: approvalId,
      decision,
      note,
    });
  }

  async cancel(runId: string) {
    return this.call("POST", `/v1/runs/${runId}/cancel`);
  }

  // ── schedules ────────────────────────────────────────────────────────────
  /** Recurring work as a first-class object: cron or a fixed interval. */
  async scheduleRun(
    workflow: "chat" | "studio_job" | "subscription_audit",
    input: Json,
    trigger: { cron?: string; everySeconds?: number; startAt?: string | Date }
  ) {
    return this.call("POST", "/v1/schedules", {
      workflow,
      input,
      cron: trigger.cron,
      every_seconds: trigger.everySeconds,
      start_at:
        trigger.startAt instanceof Date ? trigger.startAt.toISOString() : trigger.startAt,
    });
  }

  async listSchedules(): Promise<Json[]> {
    const res = await this.call("GET", "/v1/schedules");
    return res.schedules ?? [];
  }

  async deleteSchedule(scheduleId: string) {
    return this.call("DELETE", `/v1/schedules/${scheduleId}`);
  }

  /**
   * Server-sent events for a run. Resumes from `after` (or the last seen id) so a
   * dropped connection does not lose tokens: the journal is the source of truth.
   */
  async *streamRun(
    runId: string,
    options: { after?: number; follow?: boolean; signal?: AbortSignal } = {}
  ): AsyncGenerator<RunEvent> {
    const params = new URLSearchParams();
    if (options.after) params.set("after", String(options.after));
    params.set("follow", options.follow === false ? "0" : "1");
    const res = await this.client.fetchFn(
      `${this.baseUrl}/v1/runs/${runId}/events?${params.toString()}`,
      { headers: this.headers(), signal: options.signal }
    );
    if (!res.ok) throw new LeftspinError(res.status, "stream_failed", await res.text());
    if (!res.body) throw new LeftspinError(500, "no_stream", "streaming not supported by this fetch");

    const queue: RunEvent[] = [];
    const waiters: (() => void)[] = [];
    let done = false;
    const notify = () => {
      while (waiters.length) waiters.shift()!();
    };
    const feed = createSseParser((event) => {
      queue.push(event);
      notify();
    });

    const reader = res.body.getReader();
    const decoder = new TextDecoder();
    (async () => {
      try {
        while (true) {
          const { value, done: finished } = await reader.read();
          if (finished) break;
          feed(decoder.decode(value, { stream: true }));
        }
      } catch {
        /* aborted */
      } finally {
        done = true;
        notify();
      }
    })();

    while (true) {
      while (queue.length) {
        const event = queue.shift()!;
        if (event.type === "stream.end") return;
        yield event;
      }
      if (done) return;
      await new Promise<void>((resolve) => waiters.push(resolve));
    }
  }

  /** Create a chat run and stream its tokens/progress to completion. */
  async *chat(
    message: string,
    options: { clientContext?: Json; onRun?: (id: string) => void; signal?: AbortSignal } = {}
  ) {
    const { runId } = await this.createRun("chat", { message }, { clientContext: options.clientContext });
    options.onRun?.(runId);
    for await (const event of this.streamRun(runId, { signal: options.signal })) {
      yield event;
    }
  }

  // ── memory / account ──────────────────────────────────────────────────────
  async memory() {
    const res = await this.call("GET", "/v1/memory");
    return (res.memories ?? []) as { key: string; value: Json; updatedAt: string }[];
  }

  async remember(key: string, value: Json) {
    return this.call("POST", "/v1/memory", { key, value });
  }

  async forget(key: string) {
    return this.call("DELETE", `/v1/memory/${encodeURIComponent(key)}`);
  }

  async ledger(options: { verify?: boolean; runId?: string; limit?: number } = {}) {
    const params = new URLSearchParams();
    if (options.verify) params.set("verify", "1");
    if (options.runId) params.set("run_id", options.runId);
    if (options.limit) params.set("limit", String(options.limit));
    return this.call("GET", `/v1/ledger?${params.toString()}`);
  }

  async usage(window: "day" | "week" | "month" = "month") {
    return this.call("GET", `/v1/usage?window=${window}`);
  }

  async notifications() {
    return this.call("GET", "/v1/notifications");
  }

  async readNotification(id: string) {
    return this.call("POST", `/v1/notifications/${id}/read`);
  }

  async registerDevice(platform: "ios" | "android" | "web", token: string) {
    return this.call("POST", "/v1/devices", { platform, token });
  }

  /** Server-side conversion event from the client (deduplicated by the server). */
  async emitEvent(name: string, payload: Json = {}, dedupKey?: string) {
    return this.call("POST", "/v1/events", {
      name,
      payload,
      dedup_key: dedupKey,
      event_time: Math.floor(Date.now() / 1000),
    });
  }

  /** Signed artifact URL — usable directly in <Image source={{ uri }} />. */
  artifactUrl(artifactId: string, base?: string): string {
    return `${base ?? this.baseUrl}/v1/artifacts/${artifactId}`;
  }
}
