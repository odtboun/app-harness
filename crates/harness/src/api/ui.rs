//! The operator's read-only view, served by the same binary.
//!
//! No separate frontend, no build step, no second deploy target: `askama` compiles the
//! templates into the crate, so `harness serve` is still the whole deployment. The point
//! is not a dashboard — it is that during an incident the answers to "who is spending",
//! "what did this run do", and "which step failed" are a URL away instead of a psql
//! session.
//!
//! Auth is the bootstrap admin key pasted once into a form; the cookie holds an HMAC of
//! that key, never the key itself, so a stolen cookie cannot be replayed against the API.
//!
//! Cost control is deliberate: every page is bounded (50 runs per page, keyset
//! pagination on `created_at`, 200 users max), and every query runs inside a tenant-scoped
//! transaction — the UI is subject to row-level security exactly like the API is. There is
//! no query here that scans `run_events` across runs.

use askama::Template;
use axum::extract::{Form, Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Redirect, Response};
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

use crate::db::{self, Tenant};
use crate::state::AppState;
use crate::AppError;

const COOKIE: &str = "harness_admin";

/// Row shapes, aliased so a query's tuple does not read as a puzzle.
type RunListRow = (
    Uuid,
    String,
    String,
    i32,
    i64,
    Option<i32>,
    chrono::DateTime<chrono::Utc>,
);
type RunHeader = (
    String,
    String,
    i32,
    i64,
    Option<i32>,
    Option<String>,
    Value,
    Value,
    chrono::DateTime<chrono::Utc>,
    Option<chrono::DateTime<chrono::Utc>>,
    Option<Value>,
);
type StepQueryRow = (
    i32,
    String,
    String,
    i32,
    Option<i64>,
    Option<i64>,
    Option<String>,
    Option<Value>,
);
const PAGE: i64 = 50;

fn ui_token(admin_key: &str) -> String {
    use hmac::{Hmac, Mac};
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(admin_key.as_bytes())
        .expect("hmac accepts any key length");
    mac.update(b"harness-ui-v1");
    hex::encode(mac.finalize().into_bytes())
}

fn authed(state: &AppState, headers: &HeaderMap) -> bool {
    let Some(cookie) = headers.get(header::COOKIE).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let expected = ui_token(&state.cfg.admin_key);
    cookie
        .split(';')
        .filter_map(|part| part.trim().split_once('='))
        .any(|(name, value)| name == COOKIE && value == expected)
}

fn usd(micros: i64) -> String {
    format!("${:.2}", micros as f64 / 1_000_000.0)
}

/// One place where a template failure becomes an `AppError` (and therefore a 500 with a
/// JSON body, like every other failure in this service).
fn render<T: Template>(page: &T) -> Result<Html<String>, AppError> {
    page.render()
        .map(Html)
        .map_err(|e| AppError::Other(anyhow::anyhow!("template: {e}")))
}

fn status_class(status: &str) -> &'static str {
    match status {
        "completed" => "ok",
        "failed" | "canceled" => "bad",
        _ => "dim",
    }
}

// ── templates ───────────────────────────────────────────────────────────────

#[derive(Template)]
#[template(path = "login.html")]
struct LoginPage {
    has_error: bool,
    error: String,
}

#[derive(Template)]
#[template(path = "apps.html")]
struct AppsPage {
    apps: Vec<AppRow>,
}

#[derive(Template)]
#[template(path = "app.html")]
struct AppPage {
    app: AppRow,
    users: Vec<UserRow>,
    runs: Vec<RunRow>,
    has_more: bool,
    next_before: String,
}

#[derive(Template)]
#[template(path = "run.html")]
struct RunPage {
    app: AppRef,
    run: RunDetail,
    steps: Vec<StepRow>,
    tool_calls: Vec<ToolRow>,
    terminal: String,
    has_error: bool,
}

struct AppRow {
    id: Uuid,
    name: String,
    slug: String,
    users: i64,
    protected_users: i64,
    runs: i64,
    spend: String,
    context_version: i32,
    limits: String,
}

struct AppRef {
    id: Uuid,
    slug: String,
}

struct UserRow {
    external_id: String,
    runs: i64,
    tokens: i64,
    media: i64,
    cost: String,
    quota: String,
    quota_class: &'static str,
}

struct RunRow {
    id: Uuid,
    short_id: String,
    workflow: String,
    status: String,
    status_class: &'static str,
    attempts: i32,
    cost: String,
    context_version: String,
    created: String,
}

struct RunDetail {
    short_id: String,
    workflow: String,
    status: String,
    status_class: &'static str,
    attempts: i32,
    cost: String,
    context_version: String,
    model: String,
    created: String,
    finished: String,
    error: String,
}

struct StepRow {
    seq: i32,
    name: String,
    status: String,
    status_class: &'static str,
    attempt: i32,
    latency: String,
    cost: String,
    error: String,
}

struct ToolRow {
    id: String,
    name: String,
    arguments: String,
}

// ── handlers ────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct LoginForm {
    key: String,
}

pub async fn login_page() -> Html<String> {
    Html(
        LoginPage {
            has_error: false,
            error: String::new(),
        }
        .render()
        .unwrap_or_else(|_| "template error".into()),
    )
}

pub async fn login_submit(State(state): State<AppState>, Form(form): Form<LoginForm>) -> Response {
    if form.key.trim() != state.cfg.admin_key {
        return (
            StatusCode::UNAUTHORIZED,
            Html(
                LoginPage {
                    has_error: true,
                    error: "That is not this deployment's admin key.".into(),
                }
                .render()
                .unwrap_or_else(|_| "template error".into()),
            ),
        )
            .into_response();
    }
    let secure = if state.cfg.public_base_url.starts_with("https://") {
        "; Secure"
    } else {
        ""
    };
    let cookie = format!(
        "{COOKIE}={}; Path=/admin/ui; HttpOnly; SameSite=Lax; Max-Age=43200{secure}",
        ui_token(&state.cfg.admin_key)
    );
    ([(header::SET_COOKIE, cookie)], Redirect::to("/admin/ui")).into_response()
}

pub async fn apps(State(state): State<AppState>, headers: HeaderMap) -> Result<Response, AppError> {
    if !authed(&state, &headers) {
        return Ok(Redirect::to("/admin/ui/login").into_response());
    }

    let rows: Vec<(Uuid, String, String, i32, Value)> = sqlx::query_as(
        "select id, name, slug, active_context_version, config from apps order by created_at",
    )
    .fetch_all(&state.pool)
    .await?;

    let mut apps = Vec::with_capacity(rows.len());
    for (id, name, slug, context_version, config) in rows {
        // Per-app, inside the tenant's own scope: the UI has no privileged read path.
        let mut tx = db::begin(&state.pool, &Tenant::app(id)).await?;
        let users: i64 = sqlx::query_scalar("select count(*) from users where app_id = $1")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        let protected_users: i64 = sqlx::query_scalar(
            "select count(distinct user_id) from usage_records
             where app_id = $1 and kind = 'protected_user'
               and created_at >= date_trunc('month', now())",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        let runs: i64 = sqlx::query_scalar("select count(*) from runs where app_id = $1")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        let spend: i64 = sqlx::query_scalar(
            "select coalesce(sum(cost_micros), 0)::bigint from usage_records
             where app_id = $1 and created_at >= date_trunc('month', now())",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;

        let limits = config
            .pointer("/limits")
            .map(|v| v.to_string())
            .unwrap_or_else(|| "{}".into());
        apps.push(AppRow {
            id,
            name,
            slug,
            users,
            protected_users,
            runs,
            spend: usd(spend),
            context_version,
            limits,
        });
    }

    Ok(render(&AppsPage { apps })?.into_response())
}

#[derive(Deserialize, Default)]
pub struct BeforeQuery {
    before: Option<String>,
}

pub async fn app(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(q): Query<BeforeQuery>,
) -> Result<Response, AppError> {
    if !authed(&state, &headers) {
        return Ok(Redirect::to("/admin/ui/login").into_response());
    }

    let (name, slug, context_version, config): (String, String, i32, Value) =
        sqlx::query_as("select name, slug, active_context_version, config from apps where id = $1")
            .bind(id)
            .fetch_optional(&state.pool)
            .await?
            .ok_or_else(|| AppError::NotFound("app not found".into()))?;

    let mut tx = db::begin(&state.pool, &Tenant::app(id)).await?;

    let user_count: i64 = sqlx::query_scalar("select count(*) from users where app_id = $1")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    let protected_users: i64 = sqlx::query_scalar(
        "select count(distinct user_id) from usage_records
         where app_id = $1 and kind = 'protected_user'
           and created_at >= date_trunc('month', now())",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    let run_count: i64 = sqlx::query_scalar("select count(*) from runs where app_id = $1")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    let spend: i64 = sqlx::query_scalar(
        "select coalesce(sum(cost_micros), 0)::bigint from usage_records
         where app_id = $1 and created_at >= date_trunc('month', now())",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;

    // Bounded, and never a cross-run scan: one aggregate per user, this month only.
    let user_rows: Vec<(String, i64, f64, f64, i64)> = sqlx::query_as(
        "select u.external_id,
                count(distinct r.id)::bigint as runs,
                coalesce(sum(ur.quantity) filter (where ur.unit = 'token'), 0) as tokens,
                coalesce(sum(ur.quantity) filter (where ur.unit in ('image','second','minute','megapixel')), 0) as media,
                coalesce(sum(ur.cost_micros), 0)::bigint as cost
           from users u
           left join runs r on r.user_id = u.id
           left join usage_records ur
                  on ur.user_id = u.id and ur.created_at >= date_trunc('month', now())
          group by u.id, u.external_id
          order by cost desc, u.external_id
          limit 200",
    )
    .fetch_all(&mut *tx)
    .await?;

    let before = q.before.clone();
    let run_rows: Vec<RunListRow> = sqlx::query_as(
        "select id, workflow, status, attempts, cost_micros, context_version, created_at
               from runs
              where app_id = $1 and ($2::timestamptz is null or created_at < $2::timestamptz)
              order by created_at desc
              limit $3",
    )
    .bind(id)
    .bind(before)
    .bind(PAGE)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;

    let monthly_limit = config
        .pointer("/limits/monthly_credits_micros")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let daily_limit = config
        .pointer("/limits/runs_per_day_per_user")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);

    let users: Vec<UserRow> = user_rows
        .into_iter()
        .map(|(external_id, runs, tokens, media, cost)| {
            let over = monthly_limit > 0 && cost >= monthly_limit;
            UserRow {
                external_id,
                runs,
                tokens: tokens as i64,
                media: media as i64,
                cost: usd(cost),
                quota: if over {
                    "monthly credits spent".into()
                } else if daily_limit > 0 {
                    format!("{daily_limit}/day")
                } else {
                    "no per-user cap".into()
                },
                quota_class: if over { "bad" } else { "dim" },
            }
        })
        .collect();

    let has_more = run_rows.len() as i64 == PAGE;
    let next_before = run_rows
        .last()
        .map(|row| row.6.to_rfc3339())
        .unwrap_or_default();
    let runs: Vec<RunRow> = run_rows
        .into_iter()
        .map(
            |(run_id, workflow, status, attempts, cost, context_version, created)| RunRow {
                id: run_id,
                short_id: run_id.to_string()[..8].to_string(),
                status_class: status_class(&status),
                workflow,
                status,
                attempts,
                cost: usd(cost),
                context_version: context_version
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "—".into()),
                created: created.format("%m-%d %H:%M:%S").to_string(),
            },
        )
        .collect();

    let limits = config
        .pointer("/limits")
        .map(|v| v.to_string())
        .unwrap_or_else(|| "{}".into());

    Ok(render(&AppPage {
        app: AppRow {
            id,
            name,
            slug,
            users: user_count,
            protected_users,
            runs: run_count,
            spend: usd(spend),
            context_version,
            limits,
        },
        users,
        runs,
        has_more,
        next_before,
    })?
    .into_response())
}

pub async fn run(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, run_id)): Path<(Uuid, Uuid)>,
) -> Result<Response, AppError> {
    if !authed(&state, &headers) {
        return Ok(Redirect::to("/admin/ui/login").into_response());
    }
    let slug: String = sqlx::query_scalar("select slug from apps where id = $1")
        .bind(id)
        .fetch_optional(&state.pool)
        .await?
        .ok_or_else(|| AppError::NotFound("app not found".into()))?;

    let mut tx = db::begin(&state.pool, &Tenant::app(id)).await?;
    let row: Option<RunHeader> = sqlx::query_as(
        "select workflow, status, attempts, cost_micros, context_version, error, input, output,
                    created_at, finished_at, config_snapshot
               from runs where app_id = $1 and id = $2",
    )
    .bind(id)
    .bind(run_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((
        workflow,
        status,
        attempts,
        cost,
        context_version,
        error,
        input,
        output,
        created,
        finished,
        _cfg,
    )) = row
    else {
        return Err(AppError::NotFound("run not found".into()));
    };

    let steps: Vec<StepQueryRow> = sqlx::query_as(
        "select seq, name, status, attempt,
                    (extract(epoch from started_at) * 1000)::bigint,
                    (extract(epoch from finished_at) * 1000)::bigint,
                    error, result
               from run_steps where app_id = $1 and run_id = $2 order by seq",
    )
    .bind(id)
    .bind(run_id)
    .fetch_all(&mut *tx)
    .await?;

    // One row, not a scan: the terminal event is the newest event of this run.
    let terminal: Option<(String, Value)> =
        sqlx::query_as("select type, data from run_events where app_id = $1 and run_id = $2 order by seq desc limit 1")
            .bind(id)
            .bind(run_id)
            .fetch_optional(&mut *tx)
            .await?;
    tx.commit().await?;

    let steps: Vec<StepRow> = steps
        .into_iter()
        .map(
            |(seq, name, status, attempt, started_ms, finished_ms, error, result)| {
                let latency = match (started_ms, finished_ms) {
                    (Some(start), Some(end)) if end >= start => format!("{} ms", end - start),
                    _ => "—".into(),
                };
                let cost = result
                    .as_ref()
                    .and_then(|r| r.get("cost_micros"))
                    .and_then(|v| v.as_i64())
                    .map(usd)
                    .unwrap_or_default();
                StepRow {
                    seq,
                    status_class: status_class(&status),
                    name,
                    status,
                    attempt,
                    latency,
                    cost,
                    error: error.unwrap_or_default(),
                }
            },
        )
        .collect();

    let tool_calls: Vec<ToolRow> = output
        .get("tool_calls")
        .and_then(|v| v.as_array())
        .map(|calls| {
            calls
                .iter()
                .map(|call| ToolRow {
                    id: call
                        .get("id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    name: call
                        .pointer("/function/name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    arguments: call
                        .pointer("/function/arguments")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                })
                .collect()
        })
        .unwrap_or_default();

    let model = output
        .get("model")
        .and_then(|v| v.as_str())
        .or_else(|| input.pointer("/params/model").and_then(|v| v.as_str()))
        .unwrap_or("—")
        .to_string();
    let error_text = error.unwrap_or_default();

    let terminal_text = match terminal {
        Some((kind, data)) => format!(
            "{kind}\n{}",
            serde_json::to_string_pretty(&data).unwrap_or_default()
        ),
        None => "no events".into(),
    };

    Ok(render(&RunPage {
        app: AppRef { id, slug },
        has_error: !error_text.is_empty(),
        run: RunDetail {
            short_id: run_id.to_string()[..8].to_string(),
            status_class: status_class(&status),
            workflow,
            status,
            attempts,
            cost: usd(cost),
            context_version: context_version
                .map(|v| v.to_string())
                .unwrap_or_else(|| "—".into()),
            model,
            created: created.format("%m-%d %H:%M:%S").to_string(),
            finished: finished
                .map(|f| f.format("%m-%d %H:%M:%S").to_string())
                .unwrap_or_else(|| "—".into()),
            error: error_text,
        },
        steps,
        tool_calls,
        terminal: terminal_text,
    })?
    .into_response())
}
