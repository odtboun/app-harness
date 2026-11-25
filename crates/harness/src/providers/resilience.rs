//! Fault tolerance in front of the model provider: a circuit breaker plus one
//! fallback model.
//!
//! Two different failures, two different answers:
//!
//! - **A wobble** (a 429, a 502, a connect timeout) is worth exactly one retry against
//!   a second model. A demo that dies on one rate limit reads as "it doesn't work", and
//!   a single retry costs a fraction of a cent.
//! - **A provider that is down** is not worth retrying at all. After
//!   `breaker_failures` consecutive failures the breaker opens for
//!   `breaker_cooldown_secs`; calls fail fast with `provider_unavailable` instead of
//!   each holding a worker slot for the full HTTP timeout. When the cooldown elapses
//!   exactly one probe is let through (half-open): success closes the breaker, failure
//!   re-opens it.
//!
//! The correctness detail that makes retrying safe: **nothing is retried after a delta
//! has been streamed to the client.** Once bytes have reached the app, a second attempt
//! would duplicate output, so a mid-stream failure is reported as an error. The journal
//! and the client's own resume path are what make that recoverable, not a silent retry.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::anyhow;

use crate::providers::llm::{DeltaSink, Llm, LlmOutput, LlmRequest};

#[derive(Debug, Clone, Copy)]
pub struct BreakerConfig {
    /// Consecutive failures that open the breaker. 0 disables it.
    pub failures: u32,
    pub cooldown: Duration,
}

#[derive(Debug, Default)]
struct State {
    consecutive_failures: u32,
    open_until: Option<Instant>,
}

pub struct ResilientLlm {
    primary: Arc<dyn Llm>,
    /// Usually the same provider with a different model: a slug-level failover is the
    /// common case (one model is rate-limited, its neighbour is not).
    fallback: Option<Arc<dyn Llm>>,
    fallback_model: Option<String>,
    cfg: BreakerConfig,
    state: Mutex<State>,
}

impl ResilientLlm {
    pub fn new(
        primary: Arc<dyn Llm>,
        fallback: Option<Arc<dyn Llm>>,
        fallback_model: Option<String>,
        cfg: BreakerConfig,
    ) -> Self {
        Self {
            primary,
            fallback,
            fallback_model,
            cfg,
            state: Mutex::new(State::default()),
        }
    }

    /// True when a call may go to the primary. The transition out of the open state is
    /// the half-open probe, so only one caller is let through per cooldown.
    fn gate(&self) -> bool {
        let mut st = match self.state.lock() {
            Ok(st) => st,
            Err(poisoned) => poisoned.into_inner(),
        };
        match st.open_until {
            Some(until) if Instant::now() < until => false,
            Some(_) => {
                st.open_until = None;
                true
            }
            None => true,
        }
    }

    fn record_success(&self) {
        let mut st = match self.state.lock() {
            Ok(st) => st,
            Err(poisoned) => poisoned.into_inner(),
        };
        st.consecutive_failures = 0;
        st.open_until = None;
    }

    fn record_failure(&self) {
        let mut st = match self.state.lock() {
            Ok(st) => st,
            Err(poisoned) => poisoned.into_inner(),
        };
        st.consecutive_failures += 1;
        if self.cfg.failures > 0 && st.consecutive_failures >= self.cfg.failures {
            st.open_until = Some(Instant::now() + self.cfg.cooldown);
            tracing::warn!(
                failures = st.consecutive_failures,
                cooldown_secs = self.cfg.cooldown.as_secs(),
                provider = self.primary.provider_name(),
                "provider breaker open"
            );
        }
    }

    fn fallback_request(&self, req: &LlmRequest) -> Option<LlmRequest> {
        let provider = self.fallback.as_ref()?;
        let _ = provider;
        let mut req = req.clone();
        if let Some(model) = &self.fallback_model {
            req.model = model.clone();
        }
        Some(req)
    }
}

#[async_trait::async_trait]
impl Llm for ResilientLlm {
    async fn complete(&self, req: LlmRequest, delta: DeltaSink) -> anyhow::Result<LlmOutput> {
        // Shared between attempts: it tells us whether a retry is still safe.
        let emitted = Arc::new(AtomicBool::new(false));
        let sink = {
            let delta = delta.clone();
            let emitted = emitted.clone();
            Arc::new(move |chunk: crate::providers::llm::LlmDelta| {
                emitted.store(true, Ordering::Relaxed);
                delta(chunk);
            }) as DeltaSink
        };

        let primary_req = req.clone();
        let primary_result = if self.gate() {
            Some(self.primary.complete(primary_req, sink.clone()).await)
        } else {
            None
        };

        match primary_result {
            Some(Ok(out)) => {
                self.record_success();
                return Ok(out);
            }
            Some(Err(err)) => {
                self.record_failure();
                if emitted.load(Ordering::Relaxed) {
                    // bytes are already on the wire: a second attempt would duplicate them
                    return Err(err.context("provider failed after streaming started"));
                }
                if let Some(fallback_req) = self.fallback_request(&req) {
                    let fallback = self
                        .fallback
                        .as_ref()
                        .ok_or_else(|| anyhow!("fallback configured without a provider"))?;
                    tracing::warn!(
                        error = %err,
                        model = %fallback_req.model,
                        "primary model failed, trying the fallback once"
                    );
                    match fallback.complete(fallback_req, sink).await {
                        Ok(out) => return Ok(out),
                        Err(fallback_err) => {
                            return Err(err.context(format!("fallback also failed: {fallback_err}")))
                        }
                    }
                }
                Err(err)
            }
            None => {
                // breaker open: fail fast rather than hold a worker slot for a timeout
                if let Some(fallback_req) = self.fallback_request(&req) {
                    if let Some(fallback) = self.fallback.as_ref() {
                        match fallback.complete(fallback_req, sink).await {
                            Ok(out) => return Ok(out),
                            Err(fallback_err) => {
                                return Err(anyhow!("provider_unavailable: {fallback_err}"))
                            }
                        }
                    }
                }
                Err(anyhow!(
                    "provider_unavailable: {} circuit is open for {}s after {} consecutive failures",
                    self.primary.provider_name(),
                    self.cfg.cooldown.as_secs(),
                    self.cfg.failures
                ))
            }
        }
    }

    fn provider_name(&self) -> &'static str {
        self.primary.provider_name()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::llm::{ContentPart, LlmDelta, Msg};
    use std::sync::atomic::AtomicUsize;

    struct Scripted {
        name: &'static str,
        emit_before_fail: bool,
        fail: bool,
        calls: AtomicUsize,
        models: Mutex<Vec<String>>,
    }

    impl Scripted {
        fn new(name: &'static str, fail: bool, emit_before_fail: bool) -> Arc<Self> {
            Arc::new(Self {
                name,
                emit_before_fail,
                fail,
                calls: AtomicUsize::new(0),
                models: Mutex::new(Vec::new()),
            })
        }
        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl Llm for Scripted {
        async fn complete(&self, req: LlmRequest, delta: DeltaSink) -> anyhow::Result<LlmOutput> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.models.lock().unwrap().push(req.model.clone());
            if self.emit_before_fail {
                delta(LlmDelta::Text("partial answer".into()));
            }
            if self.fail {
                return Err(anyhow!("429 rate limited"));
            }
            delta(LlmDelta::Text(format!("answer from {}", self.name)));
            Ok(LlmOutput {
                text: format!("answer from {}", self.name),
                tokens_in: 1,
                tokens_out: 1,
                cost_micros: 0,
                model: req.model,
                provider: self.name.to_string(),
                cached: false,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                tool_calls: Vec::new(),
                finish_reason: "stop".into(),
            })
        }
        fn provider_name(&self) -> &'static str {
            self.name
        }
    }

    fn request() -> LlmRequest {
        LlmRequest {
            model: "primary/model".into(),
            messages: vec![Msg::user("hi")],
            temperature: 0.7,
            max_tokens: 16,
            json_mode: false,
            task: "chat".into(),
            attachments: Vec::<crate::attachment::Attachment>::new(),
            ..Default::default()
        }
    }

    fn noop_sink() -> DeltaSink {
        Arc::new(|_: LlmDelta| {})
    }

    fn breaker(failures: u32, cooldown: Duration) -> BreakerConfig {
        BreakerConfig { failures, cooldown }
    }

    #[tokio::test]
    async fn a_failed_call_is_retried_once_against_the_fallback_model() {
        let primary = Scripted::new("primary", true, false);
        let fallback = Scripted::new("fallback", false, false);
        let llm = ResilientLlm::new(
            primary.clone(),
            Some(fallback.clone()),
            Some("secondary/model".into()),
            breaker(5, Duration::from_secs(30)),
        );

        let out = llm
            .complete(request(), noop_sink())
            .await
            .expect("fallback");
        assert_eq!(out.text, "answer from fallback");
        assert_eq!(primary.calls(), 1);
        assert_eq!(fallback.calls(), 1);
        assert_eq!(
            fallback.models.lock().unwrap().as_slice(),
            ["secondary/model"],
            "the fallback runs the configured model, not the request's"
        );
    }

    #[tokio::test]
    async fn nothing_is_retried_after_a_delta_has_been_streamed() {
        let primary = Scripted::new("primary", true, true);
        let fallback = Scripted::new("fallback", false, false);
        let llm = ResilientLlm::new(
            primary.clone(),
            Some(fallback.clone()),
            None,
            breaker(5, Duration::from_secs(30)),
        );

        let err = llm
            .complete(request(), noop_sink())
            .await
            .expect_err("mid-stream failure");
        assert!(format!("{err:#}").contains("after streaming started"));
        assert_eq!(
            fallback.calls(),
            0,
            "a retry would duplicate the partial output"
        );
    }

    #[tokio::test]
    async fn the_breaker_opens_and_stops_calling_a_dead_provider() {
        let primary = Scripted::new("primary", true, false);
        let llm = ResilientLlm::new(
            primary.clone(),
            None,
            None,
            breaker(2, Duration::from_secs(30)),
        );

        assert!(llm.complete(request(), noop_sink()).await.is_err());
        assert!(llm.complete(request(), noop_sink()).await.is_err());
        assert_eq!(primary.calls(), 2);

        let err = llm
            .complete(request(), noop_sink())
            .await
            .expect_err("open");
        assert!(format!("{err}").contains("provider_unavailable"));
        assert_eq!(
            primary.calls(),
            2,
            "an open breaker does not touch the provider"
        );
    }

    #[tokio::test]
    async fn the_breaker_half_opens_after_the_cooldown() {
        let primary = Scripted::new("primary", true, false);
        let llm = ResilientLlm::new(primary.clone(), None, None, breaker(1, Duration::ZERO));

        assert!(llm.complete(request(), noop_sink()).await.is_err());
        assert_eq!(primary.calls(), 1);
        // cooldown already elapsed: exactly one probe is let through
        assert!(llm.complete(request(), noop_sink()).await.is_err());
        assert_eq!(primary.calls(), 2);
    }

    #[test]
    fn a_part_with_no_text_keeps_the_plain_shape() {
        // guards the serialisation invariant the cache key depends on
        assert_eq!(
            serde_json::to_string(&Msg::user("hi")).expect("json"),
            r#"{"role":"user","content":"hi"}"#
        );
        assert!(!serde_json::to_string(&ContentPart::text("x"))
            .expect("json")
            .is_empty());
    }
}
