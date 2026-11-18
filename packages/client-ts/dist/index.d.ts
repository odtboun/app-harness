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
    user: {
        id: string;
        externalId: string;
    };
    app: {
        id: string;
        name: string;
        slug: string;
        branding?: Json;
        models?: Json;
        limits?: Json;
    };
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
export declare class LeftspinError extends Error {
    code: string;
    status: number;
    constructor(status: number, code: string, message: string);
}
export declare class LeftspinClient {
    readonly baseUrl: string;
    readonly appKey: string;
    private fetchImpl;
    constructor(options: ClientOptions);
    /**
     * Exchange the publishable key for a short-lived user token.
     * `signature` (HMAC of `${externalUserId}|${timestamp}` with the app secret) is
     * what production apps should send; it is optional in the sandbox.
     */
    session(externalUserId: string, options?: {
        meta?: Json;
        signature?: string;
        timestamp?: number;
    }): Promise<Session>;
    /** @internal */
    parse(res: Response): Promise<Json>;
    /** @internal */
    get fetchFn(): typeof fetch;
}
export declare class Session {
    private client;
    readonly token: string;
    readonly expiresAt: number;
    readonly user: {
        id: string;
        externalId: string;
    };
    readonly app: SessionInfo["app"];
    readonly runtime: SessionInfo["runtime"];
    constructor(client: LeftspinClient, info: SessionInfo);
    get baseUrl(): string;
    private headers;
    private call;
    createRun(workflow: "chat" | "studio_job" | "subscription_audit", input: Json, options?: {
        idempotencyKey?: string;
        clientContext?: Json;
        scheduleAt?: string | Date;
    }): Promise<{
        runId: string;
        status: RunStatus;
        streamUrl: string;
    }>;
    listRuns(): Promise<RunSummary[]>;
    getRun(runId: string): Promise<{
        run: RunSummary;
        steps: {
            name: string;
            status: string;
            attempt: number;
            error?: string | null;
        }[];
        approvals: Approval[];
        artifacts: Artifact[];
        sideEffects: {
            kind: string;
            status: string;
            idempotencyKey: string;
            result: Json;
            createdAt: string;
        }[];
    }>;
    approve(runId: string, approvalId: string, decision: "approve" | "reject", note?: string): Promise<any>;
    cancel(runId: string): Promise<any>;
    /** Recurring work as a first-class object: cron or a fixed interval. */
    scheduleRun(workflow: "chat" | "studio_job" | "subscription_audit", input: Json, trigger: {
        cron?: string;
        everySeconds?: number;
        startAt?: string | Date;
    }): Promise<any>;
    listSchedules(): Promise<Json[]>;
    deleteSchedule(scheduleId: string): Promise<any>;
    /**
     * Server-sent events for a run. Resumes from `after` (or the last seen id) so a
     * dropped connection does not lose tokens: the journal is the source of truth.
     */
    streamRun(runId: string, options?: {
        after?: number;
        follow?: boolean;
        signal?: AbortSignal;
    }): AsyncGenerator<RunEvent>;
    /** Create a chat run and stream its tokens/progress to completion. */
    chat(message: string, options?: {
        clientContext?: Json;
        onRun?: (id: string) => void;
        signal?: AbortSignal;
    }): AsyncGenerator<RunEvent, void, unknown>;
    memory(): Promise<{
        key: string;
        value: Json;
        updatedAt: string;
    }[]>;
    remember(key: string, value: Json): Promise<any>;
    forget(key: string): Promise<any>;
    ledger(options?: {
        verify?: boolean;
        runId?: string;
        limit?: number;
    }): Promise<any>;
    usage(window?: "day" | "week" | "month"): Promise<any>;
    notifications(): Promise<any>;
    readNotification(id: string): Promise<any>;
    registerDevice(platform: "ios" | "android" | "web", token: string): Promise<any>;
    /** Server-side conversion event from the client (deduplicated by the server). */
    emitEvent(name: string, payload?: Json, dedupKey?: string): Promise<any>;
    /** Signed artifact URL — usable directly in <Image source={{ uri }} />. */
    artifactUrl(artifactId: string, base?: string): string;
}
