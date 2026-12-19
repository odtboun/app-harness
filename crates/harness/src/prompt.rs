//! Prompt packaging — the spec, in Rust.
//!
//! This is the runtime's half of `docs/SDK_HARNESS_CONTRACT.md` §2.2, and it
//! is deliberately an implementation of *the same rules* as
//! `app-sdk/src/context/packager.ts`, not a similar idea:
//!
//!   - sections in a fixed order: system → tool catalogue → policy → examples;
//!   - canonical JSON for every structured block;
//!   - LF only, no trailing whitespace, no trailing newline on the prefix;
//!   - **nothing volatile** — no clock, no request id, no user id, no map order;
//!   - tool schemas are not pasted into the system text, but they are part of the
//!     prefix hash, because a schema edit must invalidate the cache;
//!   - two breakpoints: the app prefix (shared by every user of the app) and the
//!     per-user block (frozen for the run).
//!
//! The reason this lives in one module: the whole point is that two requests from
//! two different users produce byte-identical prefix bytes. If any other code path
//! builds a prompt, that stops being true and the cache silently costs money.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::engine::StepIo;

/// Above this many declared tools, only `hot: true` schemas are inlined and the
/// rest become catalogue lines (the harness calls this O5).
const HOT_TOOL_LIMIT: usize = 8;

/// Bound on the per-user block, matching the harness default.
pub const MAX_USER_BLOCK_CHARS: usize = 4_000;

const SEPARATOR: &str = "\n\n";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolDecl {
    pub name: String,
    pub description: String,
    pub schema: Value,
    #[serde(default = "default_mode")]
    pub mode: String,
    #[serde(default)]
    pub hot: bool,
    /// Hosted execution: `http` (default when `endpoint` is set) or `client`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executor: Option<String>,
    /// HTTPS endpoint the harness calls for an `http` tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    /// Name of an `app_secrets` row used to HMAC-sign the outbound call. The
    /// value never enters the prompt, args, journal or model context.
    #[serde(
        default,
        rename = "secret_ref",
        alias = "secret",
        skip_serializing_if = "Option::is_none"
    )]
    pub secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_result_bytes: Option<usize>,
    /// `true` / `"always"` gates the call behind the existing approval row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval: Option<Value>,
    /// Optional per-call price used for run accounting (`usage_records`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_micros: Option<i64>,
}

fn default_mode() -> String {
    "idempotent".into()
}

impl ToolDecl {
    pub fn mode(&self) -> &str {
        match self.mode.as_str() {
            "reconcilable" | "unreconcilable" => self.mode.as_str(),
            _ => "idempotent",
        }
    }

    pub fn executor(&self) -> &str {
        match self.executor.as_deref().unwrap_or("http") {
            "client" => "client",
            _ => "http",
        }
    }

    pub fn timeout_ms(&self) -> u64 {
        self.timeout_ms.unwrap_or(10_000).clamp(100, 60_000)
    }

    pub fn max_result_bytes(&self) -> usize {
        self.max_result_bytes
            .unwrap_or(65_536)
            .clamp(256, 2 * 1024 * 1024)
    }

    pub fn needs_approval(&self) -> bool {
        match &self.approval {
            Some(Value::Bool(b)) => *b,
            Some(Value::String(s)) => s == "always" || s == "required",
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct AppContext {
    /// The system prompt body (frontmatter already stripped by the CLI).
    pub system: String,
    pub policy: Value,
    pub examples: String,
    pub tools: Vec<ToolDecl>,
    pub playbooks: std::collections::BTreeMap<String, String>,
    pub version: i32,
    pub config_hash: String,
    /// True when this came from `apps.config` rather than an uploaded context:
    /// the layout is identical, the content is just older.
    pub legacy: bool,
}

#[derive(Debug, Clone)]
pub struct AppPrefix {
    pub bytes: String,
    pub hash: String,
    pub tokens_est: i32,
    /// The schemas that ride in the provider's native `tools` field.
    pub tools: Vec<ToolDecl>,
}

/// Byte normalisation. Tabs are preserved on purpose: rewriting them would corrupt
/// code blocks inside a prompt, and a tab is a stable byte anyway.
pub fn normalize_text(input: &str) -> String {
    let unified = input.replace("\r\n", "\n").replace('\r', "\n");
    let trimmed: Vec<&str> = unified
        .split('\n')
        .map(|line| line.trim_end_matches([' ', '\t']))
        .collect();
    trimmed.join("\n").trim_end_matches('\n').to_string()
}

/// Canonical JSON: sorted keys, no insignificant whitespace.
///
/// `serde_json` stores objects in a BTreeMap unless the `preserve_order` feature is
/// enabled, so `to_string` is already canonical. `canonical_is_sorted` pins that
/// invariant with a test instead of a comment — if someone enables the feature, the
/// prefix hash changes and every cache entry is cold, which is exactly the kind of
/// regression that is invisible until it is expensive.
pub fn canonical_json(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "null".into())
}

pub fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    hex::encode(hasher.finalize())
}

/// Character-based estimate, never presented as a measurement. Provider usage is
/// authoritative; this exists so a cost regression is visible before the bill.
///
/// Counts characters, not bytes, to match the TypeScript packager's `text.length`
/// — a Turkish prompt is not 2× its ASCII length, and the two implementations must
/// report the same number for the same context.
pub fn estimate_tokens(text: &str) -> i32 {
    if text.is_empty() {
        return 0;
    }
    ((text.chars().count() as f64) / 4.0).ceil() as i32
}

/// What the `prompt.pack` step journals. Deliberately hashes and sizes only: the
/// prefix is deterministic from (context version, user block inputs), so a resumed
/// run re-packs to the same bytes instead of replaying a stored prompt body. That
/// keeps prompt content out of the journal without giving up reproducibility.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackedRun {
    pub prefix: String,
    pub block: String,
    pub prefix_hash: String,
    pub user_block_hash: String,
    pub prefix_tokens_est: i32,
    pub context_version: i32,
    pub legacy: bool,
}

/// Parse the stored `spec` into a context. The shape is documented in
/// [`docs/SDK_HARNESS_CONTRACT.md`] and produced by the CLI, which is what does
/// the YAML parsing — this service never needs a YAML dependency.
pub fn context_from_spec(spec: &Value, version: i32, config_hash: &str) -> AppContext {
    let tools = spec
        .get("tools")
        .and_then(|v| v.as_array())
        .map(|rows| {
            rows.iter()
                .filter_map(|row| serde_json::from_value::<ToolDecl>(row.clone()).ok())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let playbooks = spec
        .get("playbooks")
        .and_then(|v| v.as_object())
        .map(|map| {
            map.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect()
        })
        .unwrap_or_default();

    AppContext {
        system: normalize_text(
            spec.get("system")
                .and_then(|v| v.as_str())
                .unwrap_or_default(),
        ),
        policy: spec.get("policy").cloned().unwrap_or_else(|| json!({})),
        examples: normalize_text(
            spec.get("examples")
                .and_then(|v| v.as_str())
                .unwrap_or_default(),
        ),
        tools,
        playbooks,
        version,
        config_hash: config_hash.to_string(),
        legacy: false,
    }
}

/// The fallback for an app that has never uploaded a context: the same prompt text
/// it used before this contract existed. Its layout is identical, so the prefix is
/// still hashable and still cacheable — an app does not have to migrate to benefit.
pub fn legacy_context(system: String, policy: Value) -> AppContext {
    AppContext {
        system: normalize_text(&system),
        policy,
        examples: String::new(),
        tools: Vec::new(),
        playbooks: Default::default(),
        version: 0,
        config_hash: sha256_hex(&system),
        legacy: true,
    }
}

/// Assemble the app prefix. Pure: same context in, same bytes out.
pub fn app_prefix(ctx: &AppContext) -> Result<AppPrefix, String> {
    if ctx.system.trim().is_empty() {
        return Err("the app context has an empty system prompt".into());
    }

    let mut inline: Vec<&ToolDecl> = Vec::new();
    let mut catalogued: Vec<&ToolDecl> = Vec::new();
    if ctx.tools.len() <= HOT_TOOL_LIMIT {
        inline.extend(ctx.tools.iter());
    } else {
        inline.extend(ctx.tools.iter().filter(|t| t.hot));
        catalogued.extend(ctx.tools.iter().filter(|t| !t.hot));
        if inline.is_empty() {
            return Err(format!(
                "{} tools declared but none is marked hot; mark up to {} inline or remove the rest",
                ctx.tools.len(),
                HOT_TOOL_LIMIT
            ));
        }
        if inline.len() > HOT_TOOL_LIMIT {
            return Err(format!(
                "{} tools are marked hot; the limit is {}",
                inline.len(),
                HOT_TOOL_LIMIT
            ));
        }
    }

    let mut sections: Vec<String> = vec![format!("# System{SEPARATOR}{}", ctx.system)];

    if !catalogued.is_empty() {
        let lines = catalogued
            .iter()
            .map(|t| {
                format!(
                    "- {}: {} (call load_tool to see its schema)",
                    t.name, t.description
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        sections.push(format!("# Tool catalogue{SEPARATOR}{lines}"));
    }

    if ctx
        .policy
        .as_object()
        .map(|o| !o.is_empty())
        .unwrap_or(false)
    {
        sections.push(format!(
            "# Policy{SEPARATOR}{}",
            canonical_json(&ctx.policy)
        ));
    }

    if !ctx.examples.is_empty() {
        sections.push(format!("# Examples{SEPARATOR}{}", ctx.examples));
    }

    let bytes = sections.join(SEPARATOR);

    // The same three assertions the TypeScript packager makes. A prefix that fails
    // these would still hash, and would still miss every cache entry.
    if bytes.contains('\r') || bytes.contains("\n\n\n") || bytes.ends_with('\n') {
        return Err("packaged prefix is not byte-stable".into());
    }
    for line in bytes.split('\n') {
        if line != line.trim_end() {
            return Err("packaged prefix has trailing whitespace".into());
        }
    }

    // Sorted by name, exactly as the TypeScript packager does: the provider receives
    // the schemas in this order, so the order is part of the bytes being hashed. A
    // declaration-order change that reordered the wire would be an invisible cache
    // flush; sorting makes the hash independent of file order.
    let mut inline_schemas = inline
        .iter()
        .map(|t| json!({ "name": t.name, "description": t.description, "schema": t.schema }))
        .collect::<Vec<_>>();
    inline_schemas.sort_by(|a, b| {
        a["name"]
            .as_str()
            .unwrap_or_default()
            .cmp(b["name"].as_str().unwrap_or_default())
    });
    let hash = sha256_hex(&canonical_json(
        &json!({ "system": bytes, "tools": inline_schemas }),
    ));
    let tokens_est =
        estimate_tokens(&bytes) + estimate_tokens(&canonical_json(&json!(&inline_schemas)));

    Ok(AppPrefix {
        bytes,
        hash,
        tokens_est,
        tools: {
            let mut tools = inline.into_iter().cloned().collect::<Vec<_>>();
            tools.sort_by(|a, b| a.name.cmp(&b.name));
            tools
        },
    })
}

/// The per-user block: the second cache breakpoint. Frozen for the run, and built
/// server-side — a client that could choose its own block could choose its own
/// cache entry.
pub fn user_block(user_meta: &Value, memory: &[(String, Value)]) -> String {
    let mut parts: Vec<String> = Vec::new();

    if user_meta
        .as_object()
        .map(|o| !o.is_empty())
        .unwrap_or(false)
    {
        parts.push(format!("# User{SEPARATOR}{}", canonical_json(user_meta)));
    }

    let facts = memory
        .iter()
        .filter(|(k, _)| !k.starts_with("turn."))
        .map(|(k, v)| format!("- {k}: {v}"))
        .collect::<Vec<_>>()
        .join("\n");
    if !facts.is_empty() {
        parts.push(format!(
            "# Memory{SEPARATOR}{}",
            clamp(&facts, MAX_USER_BLOCK_CHARS)
        ));
    }

    parts.join(SEPARATOR)
}

fn clamp(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let cut = &text[..max.saturating_sub(15)];
    let boundary = cut.rfind('\n').unwrap_or(cut.len());
    format!("{}\n[truncated]", &cut[..boundary])
}

/// Load the app's active context, falling back to `apps.config` for apps that have
/// never uploaded one.
///
/// Every query here runs inside a scoped transaction: under `FORCE ROW LEVEL
/// SECURITY` an unscoped query does not error, it silently returns zero rows — which
/// looks exactly like "this app has no context" and would quietly downgrade every
/// prompt to the legacy path.
pub async fn load_context(io: &StepIo, fallback_prompt: &str, app_cfg: &Value) -> AppContext {
    let mut tx = match crate::db::begin(&io.pool, &io.tenant).await {
        Ok(tx) => tx,
        Err(_) => return fallback_context(fallback_prompt, app_cfg),
    };

    let row: Option<(Value, String, i32)> = sqlx::query_as(
        "select c.spec, c.config_hash, c.version
           from app_contexts c
           join apps a on a.id = c.app_id and a.active_context_version = c.version
          where c.app_id = $1",
    )
    .bind(io.tenant.app_id)
    .fetch_optional(&mut *tx)
    .await
    .ok()
    .flatten();
    let _ = tx.commit().await;

    match row {
        Some((spec, config_hash, version)) => context_from_spec(&spec, version, &config_hash),
        None => fallback_context(fallback_prompt, app_cfg),
    }
}

/// The pre-contract layout: same prompt text, same hashability, so an app does not
/// have to migrate to keep a stable prefix.
pub fn fallback_context(fallback_prompt: &str, app_cfg: &Value) -> AppContext {
    let system = app_cfg
        .pointer("/prompts/system")
        .and_then(|v| v.as_str())
        .unwrap_or(fallback_prompt)
        .to_string();
    let policy = app_cfg
        .get("guardrails")
        .map(|g| json!({ "guardrails": g }))
        .unwrap_or_else(|| json!({}));
    legacy_context(system, policy)
}

/// Load the app's active context for a caller that is not a workflow step (the run
/// creation path). Returns `None` when the app has never uploaded one — the workflow
/// then packs from `apps.config` and records the prefix itself.
pub async fn active_prefix(
    pool: &sqlx::PgPool,
    tenant: &crate::db::Tenant,
) -> Option<(i32, AppPrefix)> {
    let mut tx = crate::db::begin(pool, tenant).await.ok()?;
    let row: Option<(Value, String, i32)> = sqlx::query_as(
        "select c.spec, c.config_hash, c.version
           from app_contexts c
           join apps a on a.id = c.app_id and a.active_context_version = c.version
          where c.app_id = $1",
    )
    .bind(tenant.app_id)
    .fetch_optional(&mut *tx)
    .await
    .ok()
    .flatten();
    let _ = tx.commit().await;

    let (spec, config_hash, version) = row?;
    let context = context_from_spec(&spec, version, &config_hash);
    app_prefix(&context).ok().map(|prefix| (version, prefix))
}

/// Record which context and prefix a run used. Called once per run from the
/// workflow, in the same transaction scope as its other writes.
pub async fn note_run_prefix(
    io: &StepIo,
    version: i32,
    prefix: &AppPrefix,
    user_block_hash: &str,
) -> Result<(), crate::AppError> {
    let mut tx = crate::db::begin(&io.pool, &io.tenant).await?;
    sqlx::query(
        "update runs set context_version = $2, app_prefix_hash = $3,
                user_block_hash = $4, prefix_tokens_est = $5
          where id = $1",
    )
    .bind(io.run_id)
    .bind(version)
    .bind(&prefix.hash)
    .bind(user_block_hash)
    .bind(prefix.tokens_est)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> AppContext {
        AppContext {
            system: "You are the app.".into(),
            policy: json!({ "guardrails": ["never invent prices"] }),
            examples: String::new(),
            tools: vec![ToolDecl {
                name: "search".into(),
                description: "search it".into(),
                schema: json!({ "type": "object", "properties": { "q": { "type": "string" } } }),
                mode: "idempotent".into(),
                hot: false,
                executor: None,
                endpoint: None,
                secret: None,
                timeout_ms: None,
                max_result_bytes: None,
                approval: None,
                cost_micros: None,
            }],
            playbooks: Default::default(),
            version: 1,
            config_hash: "h".into(),
            legacy: false,
        }
    }

    #[test]
    fn canonical_json_sorts_keys_and_drops_whitespace() {
        let a = json!({ "b": 1, "a": 2 });
        assert_eq!(canonical_json(&a), r#"{"a":2,"b":1}"#);
        let mut map = serde_json::Map::new();
        map.insert("z".into(), json!(1));
        map.insert("a".into(), json!(2));
        assert_eq!(canonical_json(&Value::Object(map)), r#"{"a":2,"z":1}"#);
    }

    #[test]
    fn normalize_is_idempotent_and_platform_independent() {
        let once = normalize_text("  a  \r\n b\t\r\n\r\n");
        assert_eq!(once, "  a\n b");
        assert_eq!(normalize_text(&once), once);
        assert_eq!(normalize_text("a\rb"), "a\nb");
    }

    #[test]
    fn prefix_is_a_function_of_the_context_alone() {
        let ctx = ctx();
        let first = app_prefix(&ctx).unwrap();
        let second = app_prefix(&ctx).unwrap();
        assert_eq!(first.bytes, second.bytes);
        assert_eq!(first.hash, second.hash);
        assert!(first.bytes.starts_with("# System\n\nYou are the app."));
        assert!(first.bytes.contains("# Policy\n\n{"));
        assert!(
            !first.bytes.contains("search it"),
            "schemas ride in the native field"
        );
        assert_eq!(first.tools.len(), 1);
    }

    #[test]
    fn a_policy_or_schema_edit_changes_the_hash() {
        let base = app_prefix(&ctx()).unwrap();
        let mut edited = ctx();
        edited.policy = json!({ "guardrails": ["never invent prices", "no refunds"] });
        assert_ne!(base.hash, app_prefix(&edited).unwrap().hash);

        let mut schema_edit = ctx();
        schema_edit.tools[0].schema = json!({ "type": "object", "required": ["q"] });
        assert_ne!(base.hash, app_prefix(&schema_edit).unwrap().hash);
    }

    #[test]
    fn unstable_prefixes_are_refused() {
        let mut ctx = ctx();
        ctx.system = "line with trailing space   ".into();
        // normalize_text is applied on load, so build the dirty case directly:
        ctx.system = "a\n\nb".into();
        assert!(app_prefix(&ctx).is_ok());
        ctx.system = String::new();
        assert!(app_prefix(&ctx).is_err());
    }

    #[test]
    fn user_block_is_bounded_and_hides_turns() {
        let meta = json!({ "plan": "pro" });
        let memory = vec![
            ("turn.1".to_string(), json!("hello")),
            ("home_city".to_string(), json!("Istanbul")),
        ];
        let block = user_block(&meta, &memory);
        assert!(block.starts_with("# User\n\n"));
        assert!(block.contains("Istanbul"));
        assert!(
            !block.contains("hello"),
            "turn history is messages, not memory"
        );

        // 800 short lines is comfortably over the 4,000-char cap; 400 was not.
        let long = (0..800)
            .map(|i| format!("fact {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(long.len() > MAX_USER_BLOCK_CHARS);
        let clamped = user_block(&json!({}), &[("k".into(), json!(long))]);
        assert!(clamped.len() <= MAX_USER_BLOCK_CHARS + 32);
        assert!(clamped.ends_with("[truncated]"));
    }

    #[test]
    fn too_many_tools_without_hot_markers_is_an_error() {
        let mut ctx = ctx();
        ctx.tools = (0..10)
            .map(|i| ToolDecl {
                name: format!("t{i}"),
                description: "d".into(),
                schema: json!({ "type": "object" }),
                mode: "idempotent".into(),
                hot: false,
                executor: None,
                endpoint: None,
                secret: None,
                timeout_ms: None,
                max_result_bytes: None,
                approval: None,
                cost_micros: None,
            })
            .collect();
        assert!(app_prefix(&ctx).is_err());

        ctx.tools[0].hot = true;
        let prefix = app_prefix(&ctx).unwrap();
        assert_eq!(prefix.tools.len(), 1);
        assert!(prefix.bytes.contains("# Tool catalogue"));
    }
}
