//! Hosted tool calling primitives: the deterministic idempotency key, a strict
//! JSON-schema subset, SSRF-checked HTTP execution and HMAC request signing.
//!
//! The reference semantics live in the MIT App SDK (`app-sdk/src/loop/tools.ts`);
//! this module is the Rust half of the same contract. Tool declarations come from
//! the app context (`prompt::ToolDecl`), the handler/endpoint is owned by the app.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::Duration;

use futures_util::StreamExt as _;
use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use sha2::Sha256;
use sqlx::PgPool;
use uuid::Uuid;

use crate::config::Config;
use crate::db::{self, Tenant};
use crate::engine::StepIo;
use crate::prompt::{canonical_json, sha256_hex, ToolDecl};
use crate::AppError;

type HmacSha256 = Hmac<Sha256>;

/// Deterministic idempotency key: `sha256(canonicalJson({runId, step, tool, args}))`.
/// Mirrors `app-sdk/src/loop/tools.ts::idempotencyKey`; `step` is the stable
/// per-call ordinal inside the run (we pass `round * 1000 + idx`).
pub fn idempotency_key(run_id: Uuid, step: i64, tool: &str, args: &Value) -> String {
    sha256_hex(&canonical_json(&json!({
        "runId": run_id.to_string(),
        "step": step,
        "tool": tool,
        "args": args,
    })))
}

/// Validate a declaration for hosted execution. Configuration errors fail before
/// the run is queued (or at the first step, for a context uploaded without a
/// preflight), never as an opaque model retry loop.
pub fn validate_decl(decl: &ToolDecl, production: bool) -> Result<(), AppError> {
    match decl.executor() {
        "client" => Ok(()),
        "http" => {
            let Some(endpoint) = decl.endpoint.as_deref() else {
                return Err(AppError::ToolInvalid(format!(
                    "tool_invalid: tool '{}' has executor http but no endpoint; set tools/{}.yaml endpoint or executor: client",
                    decl.name, decl.name
                )));
            };
            let url = reqwest::Url::parse(endpoint).map_err(|e| {
                AppError::ToolInvalid(format!(
                    "tool_invalid: tool '{}' endpoint is not a valid URL: {e}",
                    decl.name
                ))
            })?;
            if url.scheme() != "https" && !(url.scheme() == "http" && !production) {
                return Err(AppError::ToolInvalid(format!(
                    "tool_invalid: tool '{}' endpoint must be https{}",
                    decl.name,
                    if production {
                        ""
                    } else {
                        " (http is allowed only outside production)"
                    }
                )));
            }
            if url.host_str().is_none() {
                return Err(AppError::ToolInvalid(format!(
                    "tool_invalid: tool '{}' endpoint has no host",
                    decl.name
                )));
            }
            Ok(())
        }
        other => Err(AppError::ToolInvalid(format!(
            "tool_invalid: tool '{}' has unknown executor '{other}' (expected http or client)",
            decl.name
        ))),
    }
}

pub fn provider_tools(decls: &[ToolDecl]) -> Vec<Value> {
    decls
        .iter()
        .map(|decl| {
            json!({
                "type": "function",
                "function": {
                    "name": decl.name,
                    "description": decl.description,
                    "parameters": decl.schema,
                }
            })
        })
        .collect()
}

// ─────────────────────────── JSON Schema subset ──────────────────────────────
// We enforce the subset the SDK validates (type, properties, required,
// additionalProperties:false, items, enum, const, string/number/array bounds).
// Unsupported keywords are rejected when a context is declared, not ignored.

pub fn validate_schema(schema: &Value, value: &Value) -> Vec<String> {
    let mut out = Vec::new();
    walk_schema(schema, value, "$", &mut out);
    if out.len() > 20 {
        out.truncate(20);
    }
    out
}

fn walk_schema(schema: &Value, value: &Value, path: &str, out: &mut Vec<String>) {
    if out.len() >= 20 {
        return;
    }
    match schema {
        Value::Bool(true) => {}
        Value::Bool(false) => {
            out.push(format!("{path}: no value is allowed here"));
        }
        Value::Object(s) => {
            if let Some(types) = s.get("type") {
                let allowed: Vec<&str> = match types {
                    Value::String(t) => vec![t.as_str()],
                    Value::Array(a) => a.iter().filter_map(|t| t.as_str()).collect(),
                    _ => Vec::new(),
                };
                if !allowed.is_empty() && !allowed.iter().any(|t| matches_type(t, value)) {
                    out.push(format!(
                        "{path}: expected {}, got {}",
                        allowed.join(" or "),
                        describe(value)
                    ));
                    return;
                }
            }
            if let Some(c) = s.get("const") {
                if canonical_json(c) != canonical_json(value) {
                    out.push(format!("{path}: must equal {}", canonical_json(c)));
                }
            }
            if let Some(Value::Array(allowed)) = s.get("enum") {
                if !allowed
                    .iter()
                    .any(|candidate| canonical_json(candidate) == canonical_json(value))
                {
                    out.push(format!(
                        "{path}: must be one of {}",
                        canonical_json(&Value::Array(allowed.clone()))
                    ));
                }
            }
            if let Value::Number(n) = value {
                let f = n.as_f64().unwrap_or(0.0);
                if let Some(min) = s.get("minimum").and_then(|v| v.as_f64()) {
                    if f < min {
                        out.push(format!("{path}: must be >= {min}"));
                    }
                }
                if let Some(max) = s.get("maximum").and_then(|v| v.as_f64()) {
                    if f > max {
                        out.push(format!("{path}: must be <= {max}"));
                    }
                }
                if let Some(min) = s.get("exclusiveMinimum").and_then(|v| v.as_f64()) {
                    if f <= min {
                        out.push(format!("{path}: must be > {min}"));
                    }
                }
                if let Some(max) = s.get("exclusiveMaximum").and_then(|v| v.as_f64()) {
                    if f >= max {
                        out.push(format!("{path}: must be < {max}"));
                    }
                }
                if let Some(m) = s.get("multipleOf").and_then(|v| v.as_f64()) {
                    if m != 0.0 && (f / m - (f / m).round()).abs() > 1e-9 {
                        out.push(format!("{path}: must be a multiple of {m}"));
                    }
                }
            }
            if let Value::String(st) = value {
                let len = st.chars().count() as f64;
                if let Some(min) = s.get("minLength").and_then(|v| v.as_f64()) {
                    if len < min {
                        out.push(format!(
                            "{path}: must be at least {min} characters (got {len})"
                        ));
                    }
                }
                if let Some(max) = s.get("maxLength").and_then(|v| v.as_f64()) {
                    if len > max {
                        out.push(format!(
                            "{path}: must be at most {max} characters (got {len})"
                        ));
                    }
                }
            }
            if let Value::Array(items) = value {
                if let Some(min) = s.get("minItems").and_then(|v| v.as_u64()) {
                    if (items.len() as u64) < min {
                        out.push(format!("{path}: must have at least {min} items"));
                    }
                }
                if let Some(max) = s.get("maxItems").and_then(|v| v.as_u64()) {
                    if (items.len() as u64) > max {
                        out.push(format!("{path}: must have at most {max} items"));
                    }
                }
                if let Some(item_schema) = s.get("items") {
                    for (i, item) in items.iter().enumerate() {
                        walk_schema(item_schema, item, &format!("{path}[{i}]"), out);
                    }
                }
            }
            if let Value::Object(obj) = value {
                let empty = serde_json::Map::new();
                let props = s
                    .get("properties")
                    .and_then(|v| v.as_object())
                    .unwrap_or(&empty);
                if let Some(required) = s.get("required").and_then(|v| v.as_array()) {
                    for key in required.iter().filter_map(|k| k.as_str()) {
                        if !obj.contains_key(key) {
                            out.push(format!("{path}: missing required property '{key}'"));
                        }
                    }
                }
                for (key, val) in obj {
                    if let Some(sub) = props.get(key) {
                        walk_schema(sub, val, &format!("{path}.{key}"), out);
                    } else if s.get("additionalProperties") == Some(&Value::Bool(false)) {
                        out.push(format!("{path}: unexpected property '{key}'"));
                    }
                }
            }
        }
        _ => {}
    }
}

fn matches_type(t: &str, value: &Value) -> bool {
    match t {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        "number" => value.is_number(),
        "integer" => value.is_i64() || value.is_u64(),
        _ => true,
    }
}

fn describe(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) if n.is_i64() || n.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

pub fn assert_supported_schema(schema: &Value, path: &str) -> Result<(), AppError> {
    const SUPPORTED: &[&str] = &[
        "type",
        "properties",
        "required",
        "additionalProperties",
        "items",
        "enum",
        "const",
        "minimum",
        "maximum",
        "exclusiveMinimum",
        "exclusiveMaximum",
        "multipleOf",
        "minLength",
        "maxLength",
        "minItems",
        "maxItems",
        "description",
        "title",
        "default",
        "examples",
        "$comment",
        "$schema",
        "$id",
        "format",
        "deprecated",
        "readOnly",
        "writeOnly",
    ];
    match schema {
        Value::Bool(_) => Ok(()),
        Value::Object(map) => {
            for key in map.keys() {
                if !SUPPORTED.contains(&key.as_str()) {
                    return Err(AppError::ToolInvalid(format!(
                        "tool_invalid: {path}: schema keyword '{key}' is not supported"
                    )));
                }
            }
            if let Some(props) = map.get("properties").and_then(|v| v.as_object()) {
                for (name, sub) in props {
                    assert_supported_schema(sub, &format!("{path}.properties.{name}"))?;
                }
            }
            if let Some(items) = map.get("items") {
                assert_supported_schema(items, &format!("{path}.items"))?;
            }
            if let Some(additional) = map.get("additionalProperties") {
                if !additional.is_boolean() {
                    return Err(AppError::ToolInvalid(format!(
                        "tool_invalid: {path}: additionalProperties must be true or false"
                    )));
                }
            }
            Ok(())
        }
        _ => Err(AppError::ToolInvalid(format!(
            "tool_invalid: {path}: a schema must be an object or a boolean"
        ))),
    }
}

// ───────────────────────────── SSRF + HTTP ─────────────────────────────────

/// Resolve the endpoint host and refuse anything that can reach the harness's own
/// network or cloud metadata when running in production. Loopback is allowed
/// outside production so local/test tool servers work.
pub async fn check_endpoint(url: &reqwest::Url, production: bool) -> Result<(), AppError> {
    let host = url
        .host_str()
        .ok_or_else(|| AppError::ToolInvalid("tool_invalid: endpoint has no host".into()))?;
    if !production {
        return Ok(());
    }
    let port = url.port_or_known_default().unwrap_or(443);
    let addrs: Vec<IpAddr> = match host.trim_matches(['[', ']']).parse::<IpAddr>() {
        Ok(ip) => vec![ip],
        Err(_) => tokio::net::lookup_host((host, port))
            .await
            .map_err(|e| {
                AppError::ToolInvalid(format!("tool_invalid: cannot resolve '{host}': {e}"))
            })?
            .map(|s| s.ip())
            .collect(),
    };
    if addrs.is_empty() {
        return Err(AppError::ToolInvalid(format!(
            "tool_invalid: host '{host}' resolved to no addresses"
        )));
    }
    for ip in addrs {
        if blocked_ip(ip) {
            return Err(AppError::ToolInvalid(format!(
                "tool_invalid: endpoint host '{host}' resolves to a blocked address ({ip})"
            )));
        }
    }
    Ok(())
}

pub fn blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => blocked_v4(v4),
        IpAddr::V6(v6) => blocked_v6(v6),
    }
}

fn blocked_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || (o[0] == 0)
        || (o[0] == 100 && (64..=127).contains(&o[1])) // CGNAT
        || ip.is_documentation()
}

fn blocked_v6(ip: Ipv6Addr) -> bool {
    let seg = ip.segments();
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || ip.is_unique_local()
        || ip.is_unicast_link_local()
        || (seg[0] == 0 && seg[1] == 0 && seg[2] == 0 && seg[3] == 0 && seg[4] == 0 && seg[5] == 0)
}

/// Resolve the tool's optional HMAC secret from the app's encrypted secret store.
/// A declared-but-missing secret is a config error: silently sending an unsigned
/// request would defeat the endpoint's auth.
pub async fn tool_secret(io: &StepIo, decl: &ToolDecl) -> Result<Option<String>, AppError> {
    let Some(name) = decl.secret.as_deref() else {
        return Ok(None);
    };
    let value = crate::byok::get(&io.pool, &io.cfg, &io.tenant, name)
        .await
        .map_err(|e| AppError::ToolInvalid(format!("tool_invalid: secret '{name}': {e}")))?;
    match value {
        Some(v) => Ok(Some(v)),
        None => Err(AppError::ToolInvalid(format!(
            "tool_invalid: tool '{}' references secret '{name}' but this app has not stored it",
            decl.name
        ))),
    }
}

pub fn sign_tool_body(secret: &str, timestamp: i64, body: &str) -> String {
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).expect("hmac accepts any key");
    mac.update(format!("{timestamp}.{body}").as_bytes());
    format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
}

async fn post_tool(
    io: &StepIo,
    decl: &ToolDecl,
    body: &Value,
    action: &str,
) -> Result<reqwest::Response, String> {
    let endpoint = decl
        .endpoint
        .as_deref()
        .ok_or_else(|| format!("tool '{}' has no endpoint", decl.name))?;
    let url = reqwest::Url::parse(endpoint).map_err(|e| format!("bad endpoint: {e}"))?;
    let production = io.cfg.env_name == "production" || io.cfg.env_name == "prod";
    check_endpoint(&url, production)
        .await
        .map_err(|e| e.to_string())?;
    if url.scheme() != "https" && !(url.scheme() == "http" && !production) {
        return Err("endpoint must be https".into());
    }

    let body_text = serde_json::to_string(body).map_err(|e| e.to_string())?;
    let secret = tool_secret(io, decl).await.map_err(|e| e.to_string())?;
    let timestamp = chrono::Utc::now().timestamp();
    let idem = body
        .get("idempotency_key")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let run_id = body
        .get("run_id")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let call_id = body
        .get("call_id")
        .and_then(|v| v.as_str())
        .unwrap_or_default();

    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(decl.timeout_ms()))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(format!("leftspin-harness/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| format!("http client: {e}"))?;
    let mut req = client
        .post(url)
        .header("content-type", "application/json")
        .header("idempotency-key", idem)
        .header("x-leftspin-run-id", run_id)
        .header("x-leftspin-call-id", call_id)
        .header("x-leftspin-tool", &decl.name)
        .header("x-leftspin-action", action)
        .header("x-leftspin-timestamp", timestamp.to_string())
        .body(body_text.clone());
    if let Some(secret) = secret {
        req = req.header(
            "x-leftspin-signature",
            sign_tool_body(&secret, timestamp, &body_text),
        );
    }
    req.send()
        .await
        .map_err(|e| format!("tool endpoint request failed: {e}"))
}

async fn read_json_capped(resp: reqwest::Response, cap: usize) -> Result<Value, String> {
    if let Some(len) = resp.content_length() {
        if len as usize > cap {
            return Err(format!(
                "tool response exceeded {cap} bytes (content-length {len})"
            ));
        }
    }
    let mut buf: Vec<u8> = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| format!("reading tool response: {e}"))?;
        if buf.len() + chunk.len() > cap {
            return Err(format!("tool response exceeded {cap} bytes"));
        }
        buf.extend_from_slice(&chunk);
    }
    if buf.is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_slice::<Value>(&buf)
        .map_err(|e| format!("tool response was not valid JSON: {e}"))
}

/// Execute an HTTP tool. Errors are model-visible tool failures (a role:"tool"
/// result with `is_error`), so the model can explain or choose another path —
/// except `tool_secret`/SSRF config failures which are typed `tool_invalid`.
#[allow(clippy::too_many_arguments)]
pub async fn execute_http(
    io: &StepIo,
    decl: &ToolDecl,
    run_id: Uuid,
    external_user_id: &str,
    call_id: &str,
    idem_key: &str,
    args: &Value,
    production: bool,
) -> Result<Value, String> {
    let body = json!({
        "action": "execute",
        "run_id": run_id,
        "call_id": call_id,
        "tool": decl.name,
        "args": args,
        "idempotency_key": idem_key,
        "user": { "id": external_user_id },
    });
    let url = decl
        .endpoint
        .as_deref()
        .ok_or_else(|| format!("tool '{}' has no endpoint", decl.name))?;
    let parsed = reqwest::Url::parse(url).map_err(|e| format!("bad endpoint: {e}"))?;
    check_endpoint(&parsed, production)
        .await
        .map_err(|e| e.to_string())?;
    let resp = post_tool(io, decl, &body, "execute").await?;
    let status = resp.status();
    if !status.is_success() {
        let body = read_json_capped(resp, 4096).await.unwrap_or(Value::Null);
        let snippet = body.to_string();
        return Err(format!(
            "tool endpoint returned HTTP {}: {}",
            status.as_u16(),
            snippet.chars().take(400).collect::<String>()
        ));
    }
    read_json_capped(resp, decl.max_result_bytes()).await
}

/// Ask a `reconcilable` tool whether it already holds a result for this key.
/// `Ok(None)` means "not found, safe to execute"; `Ok(Some(result))` adopts it.
pub async fn reconcile_http(
    io: &StepIo,
    decl: &ToolDecl,
    run_id: Uuid,
    call_id: &str,
    idem_key: &str,
    _production: bool,
) -> Result<Option<Value>, String> {
    let body = json!({
        "action": "reconcile",
        "run_id": run_id,
        "call_id": call_id,
        "tool": decl.name,
        "idempotency_key": idem_key,
    });
    let resp = post_tool(io, decl, &body, "reconcile").await?;
    if !resp.status().is_success() {
        return Err(format!(
            "reconcile on tool '{}' returned HTTP {}",
            decl.name,
            resp.status().as_u16()
        ));
    }
    let value = read_json_capped(resp, decl.max_result_bytes()).await?;
    if value
        .get("found")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        Ok(Some(value.get("result").cloned().unwrap_or(Value::Null)))
    } else {
        Ok(None)
    }
}

pub async fn external_user_id(pool: &PgPool, tenant: &Tenant) -> Result<String, AppError> {
    let mut tx = db::begin(pool, tenant).await?;
    let id: Option<String> = sqlx::query_scalar("select external_id from users where id = $1")
        .bind(tenant.user_id.unwrap_or_default())
        .fetch_optional(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(id.unwrap_or_default())
}

pub async fn production_mode(cfg: &Config) -> bool {
    cfg.env_name == "production" || cfg.env_name == "prod"
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn idempotency_key_matches_the_reference_shape() {
        let run = Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap();
        let args = json!({ "b": 2, "a": 1 });
        let k = idempotency_key(run, 7, "search", &args);
        let expected = sha256_hex(&canonical_json(&json!({
            "runId": "00000000-0000-0000-0000-000000000001",
            "step": 7,
            "tool": "search",
            "args": { "a": 1, "b": 2 },
        })));
        assert_eq!(k, expected);
        assert_eq!(k.len(), 64);
    }

    #[test]
    fn schema_validation_reports_actionable_issues() {
        let schema = json!({
            "type": "object",
            "properties": {
                "query": { "type": "string", "minLength": 2 },
                "limit": { "type": "integer", "minimum": 1, "maximum": 10 }
            },
            "required": ["query"],
            "additionalProperties": false
        });
        assert!(validate_schema(&schema, &json!({"query": "ok", "limit": 3})).is_empty());
        let issues = validate_schema(&schema, &json!({"limit": 99, "extra": true}));
        assert!(issues
            .iter()
            .any(|i| i.contains("missing required property 'query'")));
        assert!(issues
            .iter()
            .any(|i| i.contains("unexpected property 'extra'")));
        assert!(issues.iter().any(|i| i.contains("must be <= 10")));
        let issues = validate_schema(&schema, &json!({"query": "x"}));
        assert!(issues.iter().any(|i| i.contains("at least 2")));
    }

    #[test]
    fn sign_tool_body_is_stable_and_body_bound() {
        let a = sign_tool_body("secret", 100, r#"{"a":1}"#);
        let b = sign_tool_body("secret", 100, r#"{"a":1}"#);
        let c = sign_tool_body("secret", 100, r#"{"a":2}"#);
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert!(a.starts_with("sha256="));
    }

    #[test]
    fn ssrf_blocks_private_ips_in_production() {
        assert!(blocked_ip("169.254.169.254".parse().unwrap()));
        assert!(blocked_ip("127.0.0.1".parse().unwrap()));
        assert!(blocked_ip("10.0.0.1".parse().unwrap()));
        assert!(blocked_ip("192.168.1.1".parse().unwrap()));
        assert!(!blocked_ip("1.1.1.1".parse().unwrap()));
        assert!(blocked_ip("::1".parse().unwrap()));
    }

    #[tokio::test]
    async fn check_endpoint_blocks_loopback_in_production_but_allows_dev() {
        let url = reqwest::Url::parse("http://127.0.0.1:9000/tool").unwrap();
        assert!(check_endpoint(&url, false).await.is_ok());
        let err = check_endpoint(&url, true).await.unwrap_err();
        assert!(err.to_string().contains("blocked address"), "{err}");
    }

    #[test]
    fn declaration_validation_requires_an_https_endpoint_for_http_tools() {
        let decl = crate::prompt::ToolDecl {
            name: "echo".into(),
            description: "echo".into(),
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
        };
        assert!(validate_decl(&decl, false).is_err());
        let mut with_http = decl.clone();
        with_http.endpoint = Some("http://example.com/tool".into());
        assert!(validate_decl(&with_http, false).is_ok());
        assert!(validate_decl(&with_http, true).is_err());
        let mut with_https = decl.clone();
        with_https.endpoint = Some("https://example.com/tool".into());
        assert!(validate_decl(&with_https, true).is_ok());
        let client = crate::prompt::ToolDecl {
            executor: Some("client".into()),
            ..decl
        };
        assert!(validate_decl(&client, true).is_ok());
    }
}
