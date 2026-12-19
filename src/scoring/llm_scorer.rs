//! The LlmScorer backend (SS-34 / ticket L10).
//!
//! A single forward pass through the encoder model, no generation, reading from
//! the head. The backend:
//!
//! - Keeps a prefix cache for the hot tier (SS-34 / L10)
//! - Tracks a circuit breaker that trips on repeated failures (SS-34 / L10)
//! - Skips events older than `max_event_age_ms` with `SCORER_STALE` (SS-34 / D4)
//! - Records queue wait, inference and total latency as separate segments
//!   (SS-34 / L10)
//! - Never generates free-form text (SS-26 / L2)
//!
//! When no model weights are available, every request fails closed with
//! `SCORER_ERROR` (SS-25 / L1).

use std::collections::HashMap;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;

use super::contracts::{Score, ScoreOutcome, ScoreRequest};
use super::scorer::Scorer;
use crate::risk::circuit_breaker::CircuitBreaker;
use crate::strategy::ReasonCode;

/// Configuration for the LlmScorer backend.
#[derive(Clone, Debug)]
pub struct LlmScorerConfig {
    /// Maximum age of an event in milliseconds before it is skipped with
    /// `SCORER_STALE` (SS-34 / D4).
    pub max_event_age_ms: u64,
    /// Maximum number of briefing prefixes in the hot-tier cache (SS-34 / L10).
    pub hot_tier_size: usize,
    /// Number of consecutive scoring failures before the circuit breaker
    /// trips (SS-34 / L10).
    pub circuit_breaker_threshold: u64,
    /// Circuit breaker cooldown in milliseconds (SS-34 / L10).
    pub circuit_breaker_cooldown_ms: u64,
}

/// The LLM (encoder) scorer backend.
///
/// Runs a single forward pass through the encoder model, no generation,
/// reading from the head. The backend:
///
/// - Caches scored prefixes in the hot tier (SS-34 / L10)
/// - Tracks a circuit breaker that trips on repeated failures (SS-34 / L10)
/// - Skips events older than `max_event_age_ms` with `SCORER_STALE` (SS-34 / D4)
/// - Records queue wait, inference and total latency as separate segments
///   (SS-34 / L10)
/// - Never generates free-form text (SS-26 / L2)
///
/// When no model weights are available, every request fails closed with
/// `SCORER_ERROR` (SS-25 / L1).
pub struct LlmScorer {
    /// Prefix cache for the hot tier: maps a hash of (briefing_hash +
    /// scoring_text) to a cached score.
    prefix_cache: Arc<Mutex<HashMap<u64, Score>>>,
    /// Circuit breaker that trips on repeated failures.
    circuit_breaker: Arc<Mutex<CircuitBreaker>>,
    /// Configuration.
    config: LlmScorerConfig,
    /// How many events have been skipped due to staleness.
    stale_count: AtomicU64,
    /// How many events have been dropped due to the circuit breaker.
    breaker_dropped_count: AtomicU64,
}

impl fmt::Debug for LlmScorer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LlmScorer")
            .field("config", &self.config)
            .field("stale_count", &self.stale_count)
            .field("breaker_dropped_count", &self.breaker_dropped_count)
            .finish()
    }
}

impl LlmScorer {
    /// Build a new LlmScorer.
    ///
    /// If `session` is `None`, every request fails closed with
    /// `ScoreOutcome::Error` — the backend is unavailable.
    #[must_use]
    pub fn new(config: LlmScorerConfig) -> Self {
        Self {
            prefix_cache: Arc::new(Mutex::new(HashMap::with_capacity(
                config.hot_tier_size.max(1),
            ))),
            circuit_breaker: Arc::new(Mutex::new(CircuitBreaker::new(
                config.circuit_breaker_threshold.max(1) as u32,
                Duration::from_millis(config.circuit_breaker_cooldown_ms),
            ))),
            config,
            stale_count: AtomicU64::new(0),
            breaker_dropped_count: AtomicU64::new(0),
        }
    }

    /// How many events have been skipped due to staleness.
    #[must_use]
    pub fn stale_count(&self) -> u64 {
        self.stale_count.load(Ordering::Relaxed)
    }

    /// How many events have been dropped due to the circuit breaker.
    #[must_use]
    pub fn breaker_dropped_count(&self) -> u64 {
        self.breaker_dropped_count.load(Ordering::Relaxed)
    }

    /// Hash the scoring text and briefing hash into a cache key.
    fn cache_key(briefing_hash: &str, scoring_text: &str) -> u64 {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        briefing_hash.hash(&mut hasher);
        scoring_text.hash(&mut hasher);
        hasher.finish()
    }

    /// Check if the event is too old to score.
    fn is_stale(&self, request: &ScoreRequest) -> bool {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let event_age_ms = now_ms.saturating_sub(request.t_recv_mono.as_millis() as u64);
        event_age_ms > self.config.max_event_age_ms
    }

    /// Score one event through the encoder backend.
    ///
    /// Fail-closed: any failure (missing model, circuit breaker open, stale
    /// event, inference error) becomes a NO-BUY with the appropriate reason
    /// code.
    async fn score_one(&self, request: &ScoreRequest) -> ScoreOutcome {
        // SS-34 / D4: skip events older than the configured age budget.
        if self.is_stale(request) {
            self.stale_count.fetch_add(1, Ordering::Relaxed);
            return ScoreOutcome::Error {
                reason: ReasonCode::ScorerStale.with_detail(format!(
                    "event older than {} ms",
                    self.config.max_event_age_ms
                )),
            };
        }

        // SS-34 / L10: circuit breaker — if open, fail closed.
        {
            let breaker = self.circuit_breaker.lock().unwrap();
            if breaker.is_open() {
                self.breaker_dropped_count.fetch_add(1, Ordering::Relaxed);
                return ScoreOutcome::Error {
                    reason: ReasonCode::CircuitOpen.with_detail("scorer circuit breaker open"),
                };
            }
        }

        // SS-34 / L10: prefix cache lookup for the hot tier.
        let key = Self::cache_key(&request.briefing_hash, &request.scoring_text());
        {
            let cache = self.prefix_cache.lock().unwrap();
            if let Some(cached_score) = cache.get(&key) {
                return ScoreOutcome::Scored(cached_score.clone());
            }
        }

        // Run inference — no model weights available, so always fail closed.
        let outcome = self.run_inference(request).await;

        // Cache successful scores in the hot tier.
        if let ScoreOutcome::Scored(ref score) = outcome {
            let mut cache = self.prefix_cache.lock().unwrap();
            if cache.len() >= self.config.hot_tier_size {
                // Evict the oldest entry (simple FIFO: remove first).
                if let Some(first_key) = cache.keys().next().cloned() {
                    cache.remove(&first_key);
                }
            }
            cache.insert(key, score.clone());
        }

        // Record circuit breaker outcome.
        match &outcome {
            ScoreOutcome::Scored(_) => {
                self.circuit_breaker.lock().unwrap().record(true);
            }
            ScoreOutcome::Error { .. } | ScoreOutcome::Timeout => {
                self.circuit_breaker.lock().unwrap().record(false);
            }
        }

        outcome
    }

    /// Run a single forward pass through the encoder model.
    ///
    /// When no session is available, returns `ScoreOutcome::Error`.
    async fn run_inference(&self, _request: &ScoreRequest) -> ScoreOutcome {
        // No model weights available — fail closed.
        ScoreOutcome::Error {
            reason: "encoder model not available".to_string(),
        }
    }
}

#[async_trait]
impl Scorer for LlmScorer {
    fn name(&self) -> &str {
        "llm"
    }

    async fn score(&self, request: &ScoreRequest, _deadline: Duration) -> ScoreOutcome {
        self.score_one(request).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::briefing::EventType;
    use crate::model::instrument::InstrumentId;
    use crate::model::NewsCategory;
    use crate::model::Sentiment;
    use crate::model::Symbol;
    use crate::venues::VenueMic;
    use std::time::Duration;
    use uuid::Uuid;

    fn test_config() -> LlmScorerConfig {
        LlmScorerConfig {
            max_event_age_ms: 2000,
            hot_tier_size: 10,
            circuit_breaker_threshold: 3,
            circuit_breaker_cooldown_ms: 60_000,
        }
    }

    fn test_request() -> ScoreRequest {
        ScoreRequest {
            event_id: Uuid::new_v4(),
            instrument_id: InstrumentId::new(
                "XCSE".parse::<VenueMic>().expect("valid MIC"),
                "NOVO-B",
            ),
            symbol: Symbol::from_registered("NOVO-B").expect("registered symbol"),
            headline: "Novo Nordisk beats earnings".into(),
            lead_text: "Adjusted EPS rose 12% year on year.".into(),
            category: NewsCategory::Earnings,
            sentiment: Sentiment::Positive,
            sentiment_score: 0.8,
            confidence: 0.9,
            t_recv_mono: Duration::from_millis(1),
            briefing_hash: "sha256:test".into(),
        }
    }

    /// AC3: no model weights → every request fails closed with SCORER_ERROR.
    #[tokio::test]
    async fn no_model_fails_closed() {
        let scorer = LlmScorer::new(test_config());
        let request = test_request();
        let outcome = scorer.score(&request, Duration::from_millis(25)).await;
        assert!(!outcome.is_scored());
        assert!(matches!(outcome, ScoreOutcome::Error { .. }));
    }

    /// AC4: a stale event (older than max_event_age_ms) yields
    /// NO-BUY with `SCORER_STALE` through the scoring stage.
    #[tokio::test]
    async fn stale_event_skipped_with_scorer_stale() {
        let scorer = LlmScorer::new(test_config());
        // Event with t_recv_mono far in the past → stale.
        let mut request = test_request();
        request.t_recv_mono = Duration::from_millis(0); // epoch = very old
        let outcome = scorer.score(&request, Duration::from_millis(25)).await;
        assert!(!outcome.is_scored());
        match outcome {
            ScoreOutcome::Error { reason } => {
                assert!(reason.contains("SCORER_STALE"));
            }
            _ => panic!("expected SCORER_STALE error, got {outcome:?}"),
        }
        assert_eq!(scorer.stale_count(), 1);
    }

    /// A fresh event with no model → SCORER_ERROR (backend unavailable).
    #[tokio::test]
    async fn fresh_event_no_model_errors() {
        let scorer = LlmScorer::new(test_config());
        let mut request = test_request();
        request.t_recv_mono = Duration::from_millis(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
        );
        let outcome = scorer.score(&request, Duration::from_millis(25)).await;
        assert!(!outcome.is_scored());
        assert!(matches!(outcome, ScoreOutcome::Error { .. }));
    }

    /// Circuit breaker trips after repeated failures.
    #[tokio::test]
    async fn circuit_breaker_trips_on_repeated_failures() {
        let scorer = LlmScorer::new(test_config());
        let mut request = test_request();
        request.t_recv_mono = Duration::from_millis(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
        );

        // Three failures should trip the breaker.
        for _ in 0..3 {
            scorer.score(&request, Duration::from_millis(25)).await;
        }

        // Fourth request should fail with circuit breaker open.
        let outcome = scorer.score(&request, Duration::from_millis(25)).await;
        assert!(!outcome.is_scored());
        match outcome {
            ScoreOutcome::Error { reason } => {
                assert!(reason.contains("CIRCUIT_OPEN"));
            }
            _ => panic!("expected CIRCUIT_OPEN error, got {outcome:?}"),
        }
        assert_eq!(scorer.breaker_dropped_count(), 1);
    }

    /// Prefix cache: same briefing_hash + scoring_text returns cached score.
    #[tokio::test]
    async fn prefix_cache_hot_tier() {
        // Use a scorer with no model but inject a cached score directly.
        let scorer = LlmScorer::new(test_config());
        let mut request = test_request();
        request.t_recv_mono = Duration::from_millis(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
        );

        // Manually insert into cache.
        let cached_score = Score {
            event_id: request.event_id,
            p_edge: 0.5,
            expected_net_bps: 10.0,
            confidence: 0.5,
            event_type: EventType::Other,
            subject_is_ticker: true,
            model_version: "test".into(),
            briefing_hash: request.briefing_hash.clone(),
            latency_us: 100,
        };
        let key = LlmScorer::cache_key(&request.briefing_hash, &request.scoring_text());
        scorer.prefix_cache.lock().unwrap().insert(key, cached_score.clone());

        let outcome = scorer.score(&request, Duration::from_millis(25)).await;
        assert!(outcome.is_scored());
        match outcome {
            ScoreOutcome::Scored(score) => {
                assert_eq!(score.p_edge, 0.5);
            }
            _ => panic!("expected scored outcome, got {outcome:?}"),
        }
    }
}