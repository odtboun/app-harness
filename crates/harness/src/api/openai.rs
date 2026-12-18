//! OpenAI-compatible surface: `POST /v1/chat/completions` and an additive `/v1/models`.
//!
//! Why this exists: every mobile team already has an OpenAI client, and the SDK-less
//! path (curl, a Python script, a Vercel AI SDK project) should be able to point at the
//! App Harness by changing a base URL. It is not a second product — it is a translator in
//! front of the same run.
//!
//! The rule that keeps it honest: **a shim request is a run.** It is priced, isolated,
//! journaled, replayable and metered exactly like `POST /v1/runs`, and it appears in the
//! trace endpoint. Nothing here bypasses the engine to save a hop.
//!
//! Scope, stated plainly:
//! - **Tools are passed through; the caller executes them.** We forward `tools` and
//!   `tool_choice`, stream `tool_calls` deltas, and never execute, validate or inject a
//!   result. The client sends the next request with `role: "tool"` messages. That is why
//!   this surface needs no credential handle: no secret passes through it.
//! - **The subset is explicit.** A field outside it is a typed error, never a silent
//!   fallback — a client that thinks it set `response_format` and did not is worse than
//!   one that fails.
//! - **`user` maps to our external user id.** Without it the call is recorded against a
//!   per-app `__key__` user and the run carries `user_source: "key"`, so unattributed
//!   spend is explainable instead of invisible.
//!
//! Auth is the app's secret key as `Authorization: Bearer sk_…` — **server-side only**.
//! It is never a publishable key and never ships in an app: this surface exists for the
//! developer's server or script, not for a device.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::db::{self, Tenant};
use crate::state::AppState;

/// The fields this surface implements. Anything else is refused by name.
const SUPPORTED: &[&str] = &[
    "model",
    "messages",
    "stream",
    "stream_options",
    "max_tokens",
    "max_completion_tokens",
    "temperature",
    "top_p",
    "stop",
    "tools",
    "tool_choice",
    "response_format",
    "user",
];

fn error_body(message: impl Into<String>, kind: &str, param: Option<String>, code: &str) -> Value {
    json!({
        "error": {
            "message": message.into(),
            "type": kind,
            "param": param,
            "code": code,
        }
    })
}

fn fail(
    status: StatusCode,
    message: impl Into<String>,
    kind: &str,
    param: Option<String>,
    code: &str,
) -> Response {
    (status, Json(error_body(message, kind, param, code))).into_response()
}

/// A failed run surfaced to an OpenAI client. Provider auth/billing failures map to
/// `insufficient_quota` (402) and provider rate limits to 429, matching OpenAI's own error
/// vocabulary; everything else is a 500 `run_failed` with the provider message.
fn run_error_response(message: String) -> Response {
    let lower = message.to_lowercase();
    if lower.contains("401")
        || lower.contains("403")
        || lower.contains("user not found")
        || lower.contains("invalid api key")
        || lower.contains("unauthorized")
    {
        return fail(
            StatusCode::PAYMENT_REQUIRED,
            message,
            "insufficient_quota",
            None,
            "insufficient_quota",
        );
    }
    if lower.contains("429") || lower.contains("rate limit") {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [("retry-after", "1")],
            Json(error_body(
                message,
                "rate_limit_error",
                None,
                "rate_limit_exceeded",
            )),
        )
            .into_response();
    }
    fail(
        StatusCode::INTERNAL_SERVER_ERROR,
        message,
        "server_error",
        None,
        "run_failed",
    )
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Resolve the app from `Authorization: Bearer sk_…`. A wrong or missing key is a 401 in
/// OpenAI's shape so a client SDK surfaces it as an auth error rather than a parse error.
// `Response` *is* the error type here: every failure is an OpenAI-shaped body.
#[allow(clippy::result_large_err)]
async fn app_from_bearer(state: &AppState, headers: &HeaderMap) -> Result<Uuid, Response> {
    let key = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|v| !v.is_empty());
    let Some(key) = key else {
        return Err(fail(
            StatusCode::UNAUTHORIZED,
            "missing Authorization: Bearer <app secret key>",
            "invalid_request_error",
            None,
            "invalid_api_key",
        ));
    };
    let hash = crate::auth::hash_secret(key);
    let app: Option<Uuid> = sqlx::query_scalar("select id from apps where secret_key_hash = $1")
        .bind(hash)
        .fetch_optional(&state.pool)
        .await
        .map_err(|e| {
            fail(
                StatusCode::INTERNAL_SERVER_ERROR,
                e.to_string(),
                "server_error",
                None,
                "internal",
            )
        })?;
    let app = app.ok_or_else(|| {
        fail(
            StatusCode::UNAUTHORIZED,
            "that API key is not valid on this deployment",
            "invalid_request_error",
            None,
            "invalid_api_key",
        )
    })?;
    // A disabled app is refused before any preflight, run or provider call.
    if let Err(err) = crate::auth::require_app_enabled(state, app).await {
        return Err(fail(
            StatusCode::FORBIDDEN,
            err.to_string(),
            "invalid_request_error",
            None,
            err.code(),
        ));
    }
    Ok(app)
}

/// The tenant a shim request is metered against. With `user`, it is that user; without,
/// a per-app `__key__` user — the task says unattributed spend must be explainable, and a
/// single named row per app is the cheapest way to be honest about it.
// `Response` *is* the error type here: every failure is an OpenAI-shaped body.
#[allow(clippy::result_large_err)]
async fn tenant_for(
    state: &AppState,
    app_id: Uuid,
    user: Option<&str>,
) -> Result<(Tenant, &'static str), Response> {
    let external = user
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or("__key__");
    let source = if external == "__key__" {
        "key"
    } else {
        "request"
    };
    let meta = if source == "key" {
        json!({ "user_source": "key", "note": "shim traffic without a user field" })
    } else {
        json!({})
    };
    let meta_json = if source == "key" { meta } else { json!({}) };

    let tenant = Tenant::app(app_id);
    let mut tx = db::begin(&state.pool, &tenant).await.map_err(|e| {
        fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            e.to_string(),
            "server_error",
            None,
            "internal",
        )
    })?;
    let user_id: Uuid = sqlx::query_scalar(
        "insert into users (app_id, external_id, meta) values ($1,$2,$3)
         on conflict (app_id, external_id) do update set last_seen_at = now()
         returning id",
    )
    .bind(app_id)
    .bind(external)
    .bind(&meta_json)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| {
        let msg = e.to_string();
        let status = if msg.contains("violates check constraint") {
            StatusCode::BAD_REQUEST
        } else {
            StatusCode::INTERNAL_SERVER_ERROR
        };
        fail(
            status,
            msg,
            "invalid_request_error",
            Some("user".into()),
            "invalid_user",
        )
    })?;
    tx.commit().await.map_err(|e| {
        fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            e.to_string(),
            "server_error",
            None,
            "internal",
        )
    })?;

    Ok((Tenant::user(app_id, user_id), source))
}

/// `POST /v1/chat/completions`
pub async fn chat_completions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let app_id = match app_from_bearer(&state, &headers).await {
        Ok(id) => id,
        Err(response) => return response,
    };

    let Some(object) = body.as_object() else {
        return fail(
            StatusCode::BAD_REQUEST,
            "the request body must be a JSON object",
            "invalid_request_error",
            None,
            "invalid_request",
        );
    };

    // Explicit subset: an unknown field is refused by name. Silently ignoring `n: 2`
    // would return one choice and let the client render a broken loop.
    for key in object.keys() {
        if !SUPPORTED.contains(&key.as_str()) {
            return fail(
                StatusCode::BAD_REQUEST,
                format!(
                    "'{key}' is not supported by this deployment (supported: {})",
                    SUPPORTED.join(", ")
                ),
                "invalid_request_error",
                Some(key.clone()),
                "unsupported_parameter",
            );
        }
    }

    let messages = match object.get("messages").and_then(|v| v.as_array()) {
        Some(list) if !list.is_empty() => list.clone(),
        _ => {
            return fail(
                StatusCode::BAD_REQUEST,
                "'messages' must be a non-empty array",
                "invalid_request_error",
                Some("messages".into()),
                "invalid_messages",
            )
        }
    };
    if let Some(bad) = messages
        .iter()
        .position(|m| m.get("role").and_then(|r| r.as_str()).is_none())
    {
        return fail(
            StatusCode::BAD_REQUEST,
            format!("messages[{bad}] has no 'role'"),
            "invalid_request_error",
            Some(format!("messages[{bad}].role")),
            "invalid_messages",
        );
    }

    let stream = object
        .get("stream")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let include_usage = object
        .get("stream_options")
        .and_then(|v| v.get("include_usage"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let app_cfg = crate::workflows::app_config_for(&state.pool, app_id).await;
    let (tenant, user_source) =
        match tenant_for(&state, app_id, object.get("user").and_then(|v| v.as_str())).await {
            Ok(pair) => pair,
            Err(response) => return response,
        };

    if let Err(err) = crate::api::runs::enforce_quota(&state, &tenant, &app_cfg).await {
        // Two different refusals, two different OpenAI errors: a spent quota is 402
        // `insufficient_quota` (do not retry, upgrade), a rate is 429 `rate_limit_exceeded`
        // (retry with backoff). Collapsing both into 402 tells the wrong client story.
        return match err.code() {
            "rate_limited" => (
                StatusCode::TOO_MANY_REQUESTS,
                [("retry-after", "1")],
                Json(error_body(
                    err.to_string(),
                    "rate_limit_error",
                    None,
                    "rate_limit_exceeded",
                )),
            )
                .into_response(),
            _ => fail(
                StatusCode::PAYMENT_REQUIRED,
                err.to_string(),
                "insufficient_quota",
                None,
                "insufficient_quota",
            ),
        };
    }

    // BYOK pre-flight: fail before the run exists when no key is available at all for the
    // app's text provider preset (neither its stored secret nor a deployment-level key).
    // Without this the provider would see an empty key and return an opaque 401.
    match crate::workflows::resolve_text_key(&state.pool, &state.cfg, &tenant, &app_cfg).await {
        Ok((preset, key)) => {
            if let Err(err) =
                crate::workflows::ensure_llm_key(&state.cfg, tenant.app_id, preset, &key)
            {
                return fail(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    err.to_string(),
                    "invalid_request_error",
                    None,
                    "model_unsupported",
                );
            }
        }
        Err(err) => {
            return fail(
                StatusCode::INTERNAL_SERVER_ERROR,
                err.to_string(),
                "server_error",
                None,
                "internal",
            )
        }
    }

    let default_model = crate::workflows::llm_preset_for(&state.cfg, &app_cfg)
        .map(|preset| preset.default_model.clone())
        .unwrap_or_else(|| state.cfg.llm.default_model.clone());
    let model = object
        .get("model")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or(&default_model)
        .to_string();

    // Everything the workflow needs, in the run's own vocabulary. `params` is the
    // passthrough envelope: the workflow reads exactly these keys.
    let mut params = Map::new();
    params.insert("model".into(), json!(model));
    for key in [
        "temperature",
        "top_p",
        "stop",
        "tools",
        "tool_choice",
        "response_format",
        "max_tokens",
        "max_completion_tokens",
        "user",
    ] {
        if let Some(value) = object.get(key) {
            if !value.is_null() {
                params.insert(key.to_string(), value.clone());
            }
        }
    }
    let input = json!({
        "capability": "chat",
        "messages": messages,
        "params": params,
        "user_source": user_source,
    });

    let run_id = match create_run(&state, &tenant, &app_cfg, input).await {
        Ok(id) => id,
        Err(response) => return response,
    };

    let id = format!("chatcmpl-{}", Uuid::new_v4().simple());
    let created = now_secs();

    if stream {
        let response =
            stream_response(state, tenant, run_id, id, created, model, include_usage).await;
        return with_run_id(response, run_id);
    }

    // Non-streaming: wait for the terminal event, then answer with one object.
    let response = match await_run(&state, &tenant, run_id).await {
        Ok(output) => {
            let finish = output
                .get("finish_reason")
                .and_then(|v| v.as_str())
                .unwrap_or("stop");
            let text = output.get("text").and_then(|v| v.as_str()).unwrap_or("");
            let tool_calls = output
                .get("tool_calls")
                .cloned()
                .unwrap_or_else(|| json!([]));
            let mut message = json!({ "role": "assistant" });
            if text.is_empty() {
                message["content"] = Value::Null;
            } else {
                message["content"] = json!(text);
            }
            if tool_calls
                .as_array()
                .map(|a| !a.is_empty())
                .unwrap_or(false)
            {
                message["tool_calls"] = tool_calls;
            }
            Json(json!({
                "id": id,
                "object": "chat.completion",
                "created": created,
                "model": model,
                "choices": [{ "index": 0, "message": message, "finish_reason": finish }],
                "usage": usage_of(&output),
            }))
            .into_response()
        }
        Err(message) => run_error_response(message),
    };
    with_run_id(response, run_id)
}

fn usage_of(output: &Value) -> Value {
    let prompt = output
        .get("tokens_in")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let cached = output
        .get("cache_read_tokens")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let completion = output
        .get("tokens_out")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    json!({
        "prompt_tokens": prompt,
        "completion_tokens": completion,
        "total_tokens": prompt + completion,
        // additions, ignored by clients that do not know them
        "prompt_tokens_details": { "cached_tokens": cached },
        "leftspin_cost_micros": output.get("cost_micros").cloned().unwrap_or(json!(0)),
    })
}

/// Insert the run row. Deliberately the same columns `POST /v1/runs` writes: config
/// version and snapshot, context version and prefix hash — so a shim run is
/// indistinguishable in the trace from any other run.
#[allow(clippy::result_large_err)]
async fn create_run(
    state: &AppState,
    tenant: &Tenant,
    app_cfg: &Value,
    input: Value,
) -> Result<Uuid, Response> {
    let prefix = crate::prompt::active_prefix(&state.pool, tenant).await;
    let (context_version, app_prefix_hash, prefix_tokens_est) = match &prefix {
        Some((version, packed)) => (
            Some(*version),
            Some(packed.hash.clone()),
            Some(packed.tokens_est),
        ),
        None => (None, None, None),
    };
    let config_version: i32 = sqlx::query_scalar("select config_version from apps where id = $1")
        .bind(tenant.app_id)
        .fetch_optional(&state.pool)
        .await
        .ok()
        .flatten()
        .unwrap_or(1);

    let mut tx = db::begin(&state.pool, tenant).await.map_err(|e| {
        fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            e.to_string(),
            "server_error",
            None,
            "internal",
        )
    })?;
    let run_id: Uuid = sqlx::query_scalar(
        "insert into runs (app_id, user_id, workflow, input, config_version, config_snapshot,
                           context_version, app_prefix_hash, prefix_tokens_est)
         values ($1,$2,'model_call',$3,$4,$5,$6,$7,$8) returning id",
    )
    .bind(tenant.app_id)
    .bind(tenant.user_id)
    .bind(&input)
    .bind(config_version)
    .bind(app_cfg)
    .bind(context_version)
    .bind(&app_prefix_hash)
    .bind(prefix_tokens_est)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| {
        fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            e.to_string(),
            "server_error",
            None,
            "internal",
        )
    })?;
    tx.commit().await.map_err(|e| {
        fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            e.to_string(),
            "server_error",
            None,
            "internal",
        )
    })?;

    let _ = db::emit_event(
        &state.pool,
        tenant,
        run_id,
        "run.queued",
        json!({ "workflow": "model_call", "capability": "chat" }),
    )
    .await;
    Ok(run_id)
}

/// Poll until the run is terminal and return its output (or the failure message).
async fn await_run(state: &AppState, tenant: &Tenant, run_id: Uuid) -> Result<Value, String> {
    let deadline = std::time::Instant::now() + Duration::from_secs(300);
    loop {
        let mut tx = db::begin(&state.pool, tenant)
            .await
            .map_err(|e| e.to_string())?;
        let row: Option<(String, Option<Value>, Option<String>)> =
            sqlx::query_as("select status, output, error from runs where id = $1")
                .bind(run_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
        let _ = tx.commit().await;
        match row {
            Some((status, output, _error)) if status == "completed" => {
                return Ok(output.unwrap_or_else(|| json!({})))
            }
            Some((status, _, error)) if matches!(status.as_str(), "failed" | "canceled") => {
                return Err(error.unwrap_or_else(|| format!("run {status}")))
            }
            Some(_) => {}
            None => return Err("run disappeared".into()),
        }
        if std::time::Instant::now() > deadline {
            return Err("run did not finish within 5 minutes".into());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Tie the response to the run that produced it.
///
/// A header, not a body field: OpenAI clients ignore unknown top-level keys, but the run id
/// is *our* concept and a header is the one place a streaming and a non-streaming call can
/// both carry it before the body starts. It is what makes "this answer cost $X" checkable
/// from the client side — and it is how the invoice regression test finds its two runs.
fn with_run_id(mut response: Response, run_id: Uuid) -> Response {
    if let Ok(value) = axum::http::HeaderValue::from_str(&run_id.to_string()) {
        response.headers_mut().insert("x-leftspin-run-id", value);
    }
    response
}

fn chunk(id: &str, created: i64, model: &str, delta: Value, finish: Option<&str>) -> Event {
    Event::default().data(
        json!({
            "id": id,
            "object": "chat.completion.chunk",
            "created": created,
            "model": model,
            "choices": [{ "index": 0, "delta": delta, "finish_reason": finish }],
        })
        .to_string(),
    )
}

/// The streaming half: journal events in, OpenAI chunks out.
///
/// The run is already durable before the first byte reaches the client, so a dropped
/// connection loses the connection, not the work — the same guarantee the SDK's
/// `streamRun` gives, expressed in a protocol every OpenAI client already speaks.
async fn stream_response(
    state: AppState,
    tenant: Tenant,
    run_id: Uuid,
    id: String,
    created: i64,
    model: String,
    include_usage: bool,
) -> Response {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Result<Event, Infallible>>();
    tokio::spawn(async move {
        // role first, exactly as OpenAI does
        let _ = tx.send(Ok(chunk(
            &id,
            created,
            &model,
            json!({"role":"assistant","content":""}),
            None,
        )));

        let mut cursor = 0;
        let mut sent_finish = false;
        let tail = StreamTail {
            id: &id,
            created,
            model: &model,
            include_usage,
        };
        loop {
            let (rows, terminal) =
                match crate::api::runs::poll_events(&state.pool, &tenant, run_id, cursor).await {
                    Ok(pair) => pair,
                    Err(_) => {
                        tokio::time::sleep(Duration::from_millis(400)).await;
                        continue;
                    }
                };
            let mut finished = false;
            for (seq, kind, data) in rows {
                cursor = seq;
                match kind.as_str() {
                    "token" => {
                        let delta = data.get("delta").and_then(|v| v.as_str()).unwrap_or("");
                        if !delta.is_empty()
                            && tx
                                .send(Ok(chunk(
                                    &id,
                                    created,
                                    &model,
                                    json!({ "content": delta }),
                                    None,
                                )))
                                .is_err()
                        {
                            return;
                        }
                    }
                    "tool_call" => {
                        let mut call = json!({
                            "index": data.get("index").cloned().unwrap_or(json!(0)),
                            "type": "function",
                            "function": {
                                "arguments": data.get("arguments").cloned().unwrap_or(json!("")),
                            },
                        });
                        if let Some(call_id) = data.get("id").and_then(|v| v.as_str()) {
                            call["id"] = json!(call_id);
                        }
                        if let Some(name) = data.get("name").and_then(|v| v.as_str()) {
                            call["function"]["name"] = json!(name);
                        }
                        if tx
                            .send(Ok(chunk(
                                &id,
                                created,
                                &model,
                                json!({ "tool_calls": [call] }),
                                None,
                            )))
                            .is_err()
                        {
                            return;
                        }
                    }
                    "run.completed" => {
                        emit_terminal(
                            &tx,
                            &state,
                            &tenant,
                            run_id,
                            &tail,
                            data.get("finish_reason").and_then(|v| v.as_str()),
                        )
                        .await;
                        sent_finish = true;
                        finished = true;
                    }
                    "run.failed" => {
                        let message = data
                            .get("error")
                            .and_then(|v| v.as_str())
                            .unwrap_or("run failed");
                        let lower = message.to_lowercase();
                        let (kind, code) = if lower.contains("401")
                            || lower.contains("403")
                            || lower.contains("user not found")
                            || lower.contains("unauthorized")
                        {
                            ("insufficient_quota", "insufficient_quota")
                        } else if lower.contains("429") || lower.contains("rate limit") {
                            ("rate_limit_error", "rate_limit_exceeded")
                        } else {
                            ("server_error", "run_failed")
                        };
                        let _ = tx.send(Ok(Event::default()
                            .data(error_body(message, kind, None, code).to_string())));
                        finished = true;
                    }
                    _ => {}
                }
            }
            if terminal && !sent_finish {
                // The status says the run is over, but no terminal event arrived in this batch:
                // the poll landed inside the window between the two, or the cursor is more than
                // a page behind. Closing here without a finish chunk hands the client a stream
                // that ends mid-sentence — valid SSE, no `finish_reason`, no usage. The run row
                // is the authority, so read it and say what happened.
                emit_terminal(&tx, &state, &tenant, run_id, &tail, None).await;
                sent_finish = true;
            }
            if finished || terminal {
                let _ = tx.send(Ok(Event::default().data("[DONE]")));
                break;
            }
            tokio::time::sleep(Duration::from_millis(55)).await;
        }
    });

    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response()
}

/// Close a stream the way OpenAI does: a chunk with the finish reason, then the usage chunk when
/// the caller asked for it, then `[DONE]`.
///
/// The run's output is the authority on how the model stopped — `run.completed` carries status,
/// not `finish_reason`, and a client that sees "stop" after a tool call takes the wrong branch.
/// One read serves both the reason and the usage, and it is retried briefly because the row may
/// still be settling in the instant the terminal event is delivered.
struct StreamTail<'a> {
    id: &'a str,
    created: i64,
    model: &'a str,
    include_usage: bool,
}

async fn emit_terminal(
    tx: &tokio::sync::mpsc::UnboundedSender<Result<Event, Infallible>>,
    state: &AppState,
    tenant: &Tenant,
    run_id: Uuid,
    tail: &StreamTail<'_>,
    fallback_finish: Option<&str>,
) {
    let (id, created, model) = (tail.id, tail.created, tail.model);
    let include_usage = tail.include_usage;
    let mut output = None;
    for attempt in 0..40u64 {
        match await_run(state, tenant, run_id).await {
            Ok(o) => {
                output = Some(o);
                break;
            }
            Err(_) if attempt < 39 => tokio::time::sleep(Duration::from_millis(25)).await,
            Err(_) => break,
        }
    }
    let finish = output
        .as_ref()
        .and_then(|o| o.get("finish_reason"))
        .and_then(|v| v.as_str())
        .or(fallback_finish)
        .unwrap_or("stop")
        .to_string();
    let _ = tx.send(Ok(chunk(id, created, model, json!({}), Some(&finish))));
    if !include_usage {
        return;
    }
    // No output means the run could not be read; sending a zeroed usage would be a lie about
    // somebody's bill, so the chunk is omitted and the client's own null check catches it.
    if let Some(output) = &output {
        let usage_chunk = json!({
            "id": id,
            "object": "chat.completion.chunk",
            "created": created,
            "model": model,
            "choices": [],
            "usage": usage_of(output),
        });
        let _ = tx.send(Ok(Event::default().data(usage_chunk.to_string())));
    }
}

/// `GET /v1/models`, extended in place: OpenAI's `{object, data}` alongside the original
/// `models` array, which stays byte-identical for existing consumers.
pub fn models_payload(
    state: &AppState,
    cfg: &Value,
    bindings: &[crate::providers::binding::ModelBinding],
    app_has_llm_key: bool,
    app_has_media_key: bool,
) -> Value {
    let provider = state.media.provider_name();
    let models: Vec<Value> = bindings
        .iter()
        .map(|binding| {
            let reason = binding.unavailable_with_key(&state.cfg, app_has_media_key);
            json!({
                "capability": binding.capability,
                "provider": binding.provider_or(provider),
                "model": binding.model,
                "transport": binding.transport,
                "unit": binding.unit,
                "price_micros_per_unit": binding.price_micros,
                "available": reason.is_none(),
                "reason": reason,
            })
        })
        .collect();

    // `data[].id` must be the exact string a client sends back as `model`.
    let text_preset = crate::workflows::llm_preset_for(&state.cfg, cfg);
    let text_default = text_preset
        .map(|p| p.default_model.clone())
        .unwrap_or_else(|| state.cfg.llm.default_model.clone());
    let text_cheap = text_preset
        .map(|p| p.cheap_model.clone())
        .unwrap_or_else(|| state.cfg.llm.cheap_model.clone());
    let text_fallback = text_preset
        .map(|p| p.fallback_model.clone())
        .unwrap_or_else(|| state.cfg.llm.fallback_model.clone());
    let text_provider = text_preset
        .map(|p| p.name.clone())
        .unwrap_or_else(|| state.cfg.llm.provider.clone());
    // Live deployment: available when the app stored this preset's key or the preset
    // carries a deployment key. Mock deployment: always available offline.
    let text_available = match text_preset {
        Some(p) => app_has_llm_key || !p.api_key.trim().is_empty(),
        None => true,
    };
    let mut data: Vec<Value> = Vec::new();
    let mut seen_text_models: Vec<String> = Vec::new();
    for text_model in [Some(text_default), Some(text_cheap), text_fallback]
        .into_iter()
        .flatten()
    {
        if seen_text_models.contains(&text_model) {
            continue;
        }
        seen_text_models.push(text_model.clone());
        data.push(json!({
            "id": text_model,
            "object": "model",
            "created": 0,
            "owned_by": text_provider,
            "capability": "chat",
            "unit": "token",
            "available": text_available,
        }));
    }
    for binding in bindings {
        data.push(json!({
            "id": binding.model,
            "object": "model",
            "created": 0,
            "owned_by": binding.provider_or(provider),
            "capability": binding.capability,
            "unit": binding.unit,
            "price_micros_per_unit": binding.price_micros,
            "available": binding.unavailable_with_key(&state.cfg, app_has_media_key).is_none(),
        }));
    }

    json!({
        "object": "list",
        "data": data,
        "models": models,
    })
}

/// A tiny SSE frame buffer, so the streaming path can emit several frames per poll.
pub type Frames = VecDeque<Event>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unsupported_field_is_named_not_ignored() {
        let object = json!({ "model": "m", "messages": [], "n": 2, "logprobs": true });
        let rejected: Vec<&String> = object
            .as_object()
            .unwrap()
            .keys()
            .filter(|k| !SUPPORTED.contains(&k.as_str()))
            .collect();
        assert_eq!(rejected.len(), 2, "{rejected:?}");
        assert!(rejected.contains(&&"n".to_string()));
        assert!(rejected.contains(&&"logprobs".to_string()));
    }

    #[test]
    fn usage_counts_are_disjoint_like_the_rest_of_the_system() {
        let output = json!({
            "tokens_in": 10,
            "tokens_out": 5,
            "cache_read_tokens": 3,
            "cost_micros": 42,
        });
        let usage = usage_of(&output);
        assert_eq!(usage["prompt_tokens"], 10);
        assert_eq!(usage["completion_tokens"], 5);
        assert_eq!(usage["total_tokens"], 15);
        assert_eq!(usage["prompt_tokens_details"]["cached_tokens"], 3);
        assert_eq!(usage["leftspin_cost_micros"], 42);
    }
}
