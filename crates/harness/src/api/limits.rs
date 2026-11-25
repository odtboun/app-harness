//! Edge limits: a token bucket per caller, and a body ceiling per route.
//!
//! Two failures this prevents, both of which cost money rather than uptime:
//!
//! 1. **A leaked publishable key or a retry loop.** `pk_` is in the app binary and is
//!    shareable; without a limit, one script can drive provider spend through your key
//!    at whatever rate the worker can drain. The bucket is keyed by the forwarded
//!    client address, so one abuser is throttled without touching anyone else.
//! 2. **A body that is a denial of service.** Axum buffers the body before the handler
//!    sees it; an unbounded 500 MB POST is read into memory and only then rejected.
//!    The ceiling is per route because `/v1/attachments` legitimately takes 20 MB of
//!    media (base64-inflated), and every other route takes kilobytes.
//!
//! Deliberately not a quota: quotas are per app, account for spend, and are enforced
//! inside the run path (`enforce_quota`). This is a rate guard that never needs the
//! database, so it still works when the database is the thing being overwhelmed.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use axum::extract::State;
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;

use crate::state::AppState;

/// A classic token bucket: `burst` capacity, refilled at `rps` tokens per second.
#[derive(Debug)]
struct Bucket {
    tokens: f64,
    last: Instant,
}

impl Bucket {
    fn new(burst: f64, now: Instant) -> Self {
        Self {
            tokens: burst,
            last: now,
        }
    }

    /// Consumes one token if available. `rps` and `burst` are passed in so the bucket
    /// holds no configuration and can be unit-tested with a fake clock.
    fn allow(&mut self, rps: f64, burst: f64, now: Instant) -> bool {
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        self.last = now;
        self.tokens = (self.tokens + elapsed * rps).min(burst);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

fn buckets() -> &'static Mutex<HashMap<String, Bucket>> {
    static BUCKETS: OnceLock<Mutex<HashMap<String, Bucket>>> = OnceLock::new();
    BUCKETS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Behind Caddy, `X-Forwarded-For` is the client. Without a proxy the header is
/// absent and every caller shares one bucket, which is the safe direction: a
/// self-hosted box without a proxy is a single-tenant box.
fn caller_key(headers: &axum::http::HeaderMap) -> String {
    headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "local".to_string())
}

pub async fn limit(
    State(state): State<AppState>,
    req: axum::extract::Request,
    next: Next,
) -> Response {
    let cfg = &state.cfg;
    // health checks must never be throttled: they are the platform's liveness signal
    if req.uri().path() == "/v1/health" {
        return next.run(req).await;
    }

    let rps = cfg.rate_limit_rps as f64;
    if rps <= 0.0 {
        return next.run(req).await;
    }
    let burst = cfg.rate_limit_burst.max(1) as f64;
    let key = caller_key(req.headers());
    let allowed = {
        let now = Instant::now();
        let mut map = match buckets().lock() {
            Ok(map) => map,
            // a poisoned lock must not take the API down: fail open, log once
            Err(poisoned) => poisoned.into_inner(),
        };
        // bound the map: a spoofed X-Forwarded-For would otherwise grow it forever
        if map.len() > 10_000 {
            let stale: Vec<String> = map
                .iter()
                .filter(|(_, b)| now.saturating_duration_since(b.last).as_secs() > 300)
                .map(|(k, _)| k.clone())
                .collect();
            for k in stale {
                map.remove(&k);
            }
            if map.len() > 10_000 {
                map.clear();
            }
        }
        map.entry(key)
            .or_insert_with(|| Bucket::new(burst, now))
            .allow(rps, burst, now)
    };

    if allowed {
        next.run(req).await
    } else {
        tracing::warn!(path = %req.uri().path(), "rate limited");
        (
            StatusCode::TOO_MANY_REQUESTS,
            [("retry-after", "1")],
            Json(json!({
                "error": {
                    "code": "rate_limited",
                    "message": "too many requests; retry after one second"
                }
            })),
        )
            .into_response()
    }
}

/// The per-app bucket: a partner's server may be one address with thousands of users, so
/// an IP limit is the wrong shape for abuse coming through one integration. `rps` comes
/// from the app's own `limits.rps`, defaulting to 20.
pub fn allow_app(app_id: uuid::Uuid, rps: u32) -> bool {
    if rps == 0 {
        return true;
    }
    let now = Instant::now();
    let burst = (rps as f64 * 2.0).max(4.0);
    let mut map = match buckets().lock() {
        Ok(map) => map,
        Err(poisoned) => poisoned.into_inner(),
    };
    map.entry(format!("app:{app_id}"))
        .or_insert_with(|| Bucket::new(burst, now))
        .allow(rps as f64, burst, now)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_burst_is_allowed_then_the_bucket_throttles() {
        let t0 = Instant::now();
        let mut bucket = Bucket::new(3.0, t0);
        assert!(bucket.allow(1.0, 3.0, t0));
        assert!(bucket.allow(1.0, 3.0, t0));
        assert!(bucket.allow(1.0, 3.0, t0));
        assert!(!bucket.allow(1.0, 3.0, t0), "burst exhausted");
    }

    #[test]
    fn tokens_refill_at_the_configured_rate() {
        let t0 = Instant::now();
        let mut bucket = Bucket::new(1.0, t0);
        assert!(bucket.allow(1.0, 1.0, t0));
        assert!(!bucket.allow(1.0, 1.0, t0));
        // half a second at 1 rps is not enough for a whole token
        assert!(!bucket.allow(1.0, 1.0, t0 + Duration::from_millis(500)));
        // a full second is
        assert!(bucket.allow(1.0, 1.0, t0 + Duration::from_secs(1)));
    }

    #[test]
    fn refill_never_exceeds_the_burst() {
        let t0 = Instant::now();
        let mut bucket = Bucket::new(2.0, t0);
        assert!(bucket.allow(1.0, 2.0, t0 + Duration::from_secs(3600)));
        assert!(bucket.allow(1.0, 2.0, t0 + Duration::from_secs(3600)));
        assert!(
            !bucket.allow(1.0, 2.0, t0 + Duration::from_secs(3600)),
            "an hour of idle time is still a burst of 2, not 3600"
        );
    }

    #[test]
    fn the_caller_key_is_the_first_forwarded_hop() {
        let mut headers = axum::http::HeaderMap::new();
        assert_eq!(caller_key(&headers), "local");
        headers.insert(
            "x-forwarded-for",
            "203.0.113.9, 10.0.0.1".parse().expect("header"),
        );
        assert_eq!(caller_key(&headers), "203.0.113.9");
    }
}
