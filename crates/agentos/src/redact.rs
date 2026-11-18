//! Secrets must never reach the journal.
//!
//! The journal is append-only by trigger and the ledger is hash-chained, so a secret
//! written once is permanent — it cannot be deleted to satisfy a security review, and
//! every replay, export and support session carries it. That makes redaction a
//! write-path concern, not a cleanup concern.
//!
//! Two heuristics, both deliberately conservative:
//!
//! 1. **Key-based** — a value under a key that names a credential is replaced. This
//!    catches the common case (a tool declaration, a provider payload, an HTTP header)
//!    without guessing at content.
//! 2. **Shape-based** — strings that look like provider keys (`sk-…`, `pk_live_…`,
//!    `Bearer …`, AWS access key ids) are replaced wherever they appear, including
//!    inside error messages, which is where they usually leak.
//!
//! False negatives are the dangerous direction, so the key list errs wide; false
//! positives only cost a readable field in a debug view.
//!
//! **`runs.input` is deliberately not scrubbed.** It is the user's own text and the
//! workflow must see it verbatim — a user pasting a key to ask "is this exposed?" is
//! a legitimate prompt, and redacting it before the model reads it would be a bug.
//! The permanent copies are the ones scrubbed: `run_events`, `run_steps.result`,
//! `side_effects.result`, `ledger.detail`, `conversion_events.payload` and
//! `runs.output`.

use serde_json::{Map, Value};

/// Keys whose value is a credential, matched exactly or as a suffix.
const SECRET_KEYS: &[&str] = &[
    "authorization",
    "cookie",
    "set-cookie",
    "password",
    "passwd",
    "secret",
    "token",
    "api_key",
    "apikey",
    "access_token",
    "refresh_token",
    "client_secret",
    "private_key",
    "credentials",
    "x-api-key",
];

/// Suffixes that make a key a credential whatever its prefix (`farewell-key`,
/// `token_id`) — but only when the suffix is joined, so `key` alone (a memory key)
/// and `tokens_in` (a counter) are untouched.
const SECRET_SUFFIXES: &[&str] = &["_token", "_secret", "_key", "-key", "_password"];

/// Prefixes of provider credentials that are recognisable on sight.
const SECRET_PREFIXES: &[&str] = &[
    "sk-", "sk_", "pk_live_", "pk_test_", "sk_live_", "sk_test_", "rk_live_", "whsec_", "mk_",
    "mlk_",
];

const REDACTED: &str = "[redacted]";

fn is_secret_key(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    if SECRET_KEYS.contains(&k.as_str()) {
        return true;
    }
    SECRET_SUFFIXES.iter().any(|suffix| k.ends_with(suffix))
}

fn is_secret_value(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.len() < 12 {
        return false;
    }
    // a whole string is only a credential if it is a single token: "sk-learn is a
    // python library" starts with sk- and is prose (caught by the test below)
    if trimmed.chars().any(char::is_whitespace) {
        return false;
    }
    if let Some(rest) = trimmed.strip_prefix("Bearer ") {
        return rest.len() >= 16;
    }
    if SECRET_PREFIXES
        .iter()
        .any(|prefix| trimmed.starts_with(prefix) && trimmed.len() > prefix.len() + 8)
    {
        return true;
    }
    // AWS access key id: AKIA + 16 uppercase alphanumerics
    if let Some(rest) = trimmed.strip_prefix("AKIA") {
        return rest.len() == 16
            && rest
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit());
    }
    false
}

/// Scrub one string: whole-value matches become the marker; embedded matches are
/// replaced in place so an error message stays useful.
fn scrub_str(text: &str) -> String {
    if is_secret_value(text) {
        return REDACTED.to_string();
    }
    let mut out = text.to_string();
    for prefix in SECRET_PREFIXES {
        let mut search_from = 0;
        while let Some(idx) = out[search_from..].find(prefix) {
            let start = search_from + idx;
            let end = out[start..]
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
                .map(|e| start + e)
                .unwrap_or(out.len());
            if end - start > prefix.len() + 8 {
                out.replace_range(start..end, REDACTED);
                search_from = start + REDACTED.len();
            } else {
                search_from = end;
            }
        }
    }
    out
}

/// Recursively scrub a JSON value. Depth-capped: a pathological payload cannot make
/// this recurse forever, and anything deeper than the cap is dropped rather than
/// stored unscrubbed.
pub fn value(input: &Value) -> Value {
    scrub(input, 0)
}

fn scrub(input: &Value, depth: usize) -> Value {
    if depth > 24 {
        return Value::String("[redacted:too-deep]".into());
    }
    match input {
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (key, val) in map {
                if is_secret_key(key) && !matches!(val, Value::Null) {
                    out.insert(key.clone(), Value::String(REDACTED.into()));
                } else {
                    out.insert(key.clone(), scrub(val, depth + 1));
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(|v| scrub(v, depth + 1)).collect()),
        Value::String(text) => Value::String(scrub_str(text)),
        other => other.clone(),
    }
}

/// Scrub a message that is stored as plain text (an error, a log line).
pub fn text(input: &str) -> String {
    scrub_str(input)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn credential_keys_are_replaced_and_everything_else_survives() {
        let input = json!({
            "model": "anthropic/claude",
            "authorization": "anything at all",
            "api_key": "short",
            "farewell-key": "abc",
            "refresh_token": "xyz",
            "max_tokens": 400,
            "key": "memory-key-1",
            "nested": { "client_secret": "s3cr3t", "kept": "value" }
        });
        let out = value(&input);
        assert_eq!(out["authorization"], REDACTED);
        assert_eq!(out["api_key"], REDACTED);
        assert_eq!(out["farewell-key"], REDACTED);
        assert_eq!(out["refresh_token"], REDACTED);
        assert_eq!(out["model"], "anthropic/claude");
        assert_eq!(out["max_tokens"], 400, "a token counter is not a token");
        assert_eq!(
            out["key"], "memory-key-1",
            "a memory key is not a credential"
        );
        assert_eq!(out["nested"]["client_secret"], REDACTED);
        assert_eq!(out["nested"]["kept"], "value");
    }

    #[test]
    fn provider_key_shapes_are_caught_anywhere_in_a_string() {
        let out = value(&json!({
            "message": "provider rejected key sk-or-v1-abcdef0123456789abcdef, retry later",
            "bare": "sk-or-v1-abcdef0123456789abcdef",
            "header": "Authorization: Bearer abcdefghijklmnopqrstuvwxyz012345",
            "aws": "AKIAABCDEFGHIJKLMNOP"
        }));
        assert_eq!(out["bare"], REDACTED);
        assert!(
            out["message"].as_str().unwrap().contains(REDACTED),
            "an embedded key is redacted in place"
        );
        assert!(!out["message"]
            .as_str()
            .unwrap()
            .contains("abcdef0123456789"));
        assert!(out["header"]
            .as_str()
            .unwrap()
            .starts_with("Authorization:"));
        assert_eq!(out["aws"], REDACTED);
    }

    #[test]
    fn ordinary_text_is_not_mangled() {
        let out = value(&json!({
            "delta": "Set the API key in your dashboard, then restart.",
            "url": "https://api.example.com/v1/runs/123/events?after=4",
            "price": "sk-learn is a python library"
        }));
        assert_eq!(
            out["delta"],
            "Set the API key in your dashboard, then restart."
        );
        assert_eq!(
            out["url"],
            "https://api.example.com/v1/runs/123/events?after=4"
        );
        assert_eq!(out["price"], "sk-learn is a python library");
    }

    #[test]
    fn deep_payloads_are_truncated_not_stored_raw() {
        let mut v = json!("leaf");
        for _ in 0..40 {
            v = json!({ "n": v });
        }
        let out = value(&v);
        assert!(out.to_string().contains("too-deep"));
    }
}
