//! Replay runner for deterministic strategy evaluation (spec §13 Phase 2).
//!
//! The replay runner executes a fixture through the evaluator with
//! deterministic clock control and fault injection, producing a detailed
//! comparison report against expected decisions.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;

use crate::model::{NewsEvent, Symbol, Quote, Position, OrderSide};
use crate::feeds::market_data::InMemoryQuoteProvider;
use crate::strategy::{Evaluator, EvaluatorThresholds, EventFilter};
use crate::replay::fixture::{ReplayFixture, ReplayEvent};
use crate::replay::fault::{FaultInjector, FaultConfig, FaultType};
use crate::replay::clock::{ReplayClock, ClockConfig};
use crate::telemetry::metrics::LatencySnapshot;
use crate::strategy::{EvaluatorThresholds, EventFilter};
use crate::replay::ReplayError;

/// Configuration for the replay runner.
#[derive(Clone, Debug)]
pub struct ReplayConfig {
    /// Whether to use deterministic clock (true) or real clock (false).
    pub deterministic_clock: bool,
    /// Whether to stop on first mismatch (fail-fast).
    pub fail_fast: bool,
    /// Whether to collect latency snapshots.
    pub collect_latency: bool,
    /// Quote provider to use (None = use quiet synthetic quotes).
    pub quote_provider: Option<Box<dyn QuoteProvider>>,
    /// Maximum number of events to process (None = all).
    pub max_events: Option<usize>,
    /// Whether to record latency snapshots.
    pub record_latency: bool,
}

impl Default for ReplayConfig {
    fn default() -> Self {
        Self {
            deterministic_clock: true,
            fail_fast: false,
            collect_latency: true,
            quote_provider: None,
            max_events: None,
            record_latency: true,
        }
    }
}

/// Trait for providing quotes during replay.
pub trait QuoteProvider: Send + Sync {
    fn get_quote(&self, symbol: &crate::model::Symbol) -> Option<crate::model::Quote>;
}

/// Default synthetic quote provider for replay.
#[derive(Clone)]
pub struct DefaultQuoteProvider {
    base_price: f64,
}

impl DefaultQuoteProvider {
    pub fn new(base_price: f64) -> Self {
        Self { base_price }
    }
}

impl QuoteProvider for DefaultQuoteProvider {
    fn get_quote(&self, symbol: &crate::model::Symbol) -> Option<crate::model::Quote> {
        Some(InMemoryQuoteProvider::mock_quote(*symbol, self.base_price))
    }
}

/// Result of a single event replay.
#[derive(Clone, Debug)]
pub struct EventReplayResult {
    pub event_index: usize,
    pub event_id: String,
    pub symbol: String,
    pub expected_decision: Option<String>,
    pub actual_decision: String,
    pub matched: bool,
    pub latency_snapshot: Option<crate::telemetry::metrics::LatencySnapshot>,
    pub fault_applied: Option<String>,
}

/// Result of a full replay run.
#[derive(Clone, Debug)]
pub struct ReplayResult {
    /// Whether all decisions matched expected (for deterministic runs).
    pub decisions_match: bool,
    /// Number of events processed.
    pub events_processed: usize,
    /// Number of BUY decisions.
    pub buys: usize,
    /// Number of NO-BUY decisions.
    pub no_buys: usize,
    /// Detailed per-event results.
    pub event_results: Vec<EventReplayResult>,
    /// Fault configuration used (if any).
    pub fault_config: Option<crate::replay::FaultConfig>,
    /// Any errors encountered during replay.
    pub errors: Vec<String>,
    /// Total replay duration.
    pub duration: std::time::Duration,
}

impl ReplayResult {
    /// Check if the replay passed (no errors, decisions match for deterministic runs).
    pub fn passed(&self) -> bool {
        self.errors.is_empty() && self.decisions_match
    }
    
    /// Get summary statistics.
    pub fn summary(&self) -> String {
        format!(
            "events={} buys={} no_buys={} match={} errors={} duration={:?}",
            self.events_processed,
            self.buys,
            self.no_buys,
            self.decisions_match,
            self.errors.len(),
            self.duration
        )
    }
    
    /// Get mismatched events.
    pub fn mismatches(&self) -> Vec<&EventReplayResult> {
        self.event_results.iter().filter(|r| !r.matched).collect()
    }
}

/// Replay runner that executes a fixture through the evaluator.
pub struct ReplayRunner {
    fixture: crate::replay::fixture::ReplayFixture,
    evaluator: crate::strategy::Evaluator,
    clock: crate::replay::clock::ReplayClock,
    fault_injector: FaultInjector,
    config: ReplayConfig,
    quote_provider: Box<dyn QuoteProvider>,
}

impl ReplayRunner {
    /// Create a new replay runner.
    pub fn new(
        fixture: crate::replay::fixture::ReplayFixture,
        evaluator: crate::strategy::Evaluator,
        clock: crate::replay::clock::ReplayClock,
        fault_injector: FaultInjector,
    ) -> Self {
        Self {
            fixture,
            evaluator,
            clock,
            fault_injector,
            config: ReplayConfig::default(),
            quote_provider: Box::new(DefaultQuoteProvider::new(200.0)),
        }
    }
    
    /// Create a replay runner with custom configuration.
    pub fn with_config(
        fixture: crate::replay::fixture::ReplayFixture,
        evaluator: crate::strategy::Evaluator,
        clock: crate::replay::clock::ReplayClock,
        fault_injector: FaultInjector,
        config: ReplayConfig,
    ) -> Self {
        let quote_provider: Box<dyn QuoteProvider> = config.quote_provider
            .unwrap_or_else(|| Box::new(DefaultQuoteProvider::new(200.0)));
        
        Self {
            fixture,
            evaluator,
            clock,
            fault_injector,
            config,
            quote_provider,
        }
    }
    
    /// Run the replay and return results.
    pub fn run(&self) -> crate::replay::ReplayResult {
        let start = std::time::Instant::now();
        let mut event_results = Vec::new();
        let mut buys = 0;
        let mut no_buys = 0;
        let mut errors = Vec::new();
        let mut decisions_match = true;
        
        let events_to_process = if let Some(max) = self.config.max_events {
            self.fixture.events.iter().take(max).collect()
        } else {
            self.fixture.events.iter().collect()
        };
        
        for (index, replay_event) in event_results.iter().enumerate() {
            // Check for fault injection at this index
            let fault_applied = self.check_and_apply_faults(&replay_event, index);
            
            // Get quote for this symbol
            let quote = self.get_quote(&replay_event.event.symbol);
            
            // Check if there's an existing position (simplified - no position tracking in replay)
            let position = self.get_position(&replay_event.event.symbol);
            
            // Record latency start
            let latency_start = self.clock.now_mono();
            
            // Evaluate the event
            let decision = self.evaluator.evaluate(
                &replay_event.event,
                quote.as_ref(),
                position.as_ref(),
            );
            
            // Record latency
            let latency_snapshot = if self.config.record_latency {
                let latency_end = self.clock.now_mono();
                let duration = latency_end.micros_since(latency_start);
                Some(crate::telemetry::metrics::LatencySnapshot {
                    event_id: replay_event.event.id,
                    feed_to_rules_us: Some(duration),
                    rules_to_submit_us: Some(0), // Would need more detailed timing
                    submit_to_ack_us: None,
                    ack_to_fill_us: None,
                })
            } else {
                None
            };
            
            // Check against expected decision
            let actual_decision = decision.reason().to_string();
            let matched = replay_event.expected_decision
                .as_ref()
                .map(|expected| expected == &actual_decision)
                .unwrap_or(true); // If no expected decision, consider it a match
            
            if !matched {
                decisions_match = false;
                if self.config.fail_fast {
                    errors.push(format!("Event {}: decision mismatch - expected {:?}, got {}", 
                        index, replay_event.expected_decision, actual_decision));
                    break;
                }
            }
            
            if decision.is_buy() {
                buys += 1;
            } else {
                no_buys += 1;
            }
            
            event_results.push(EventReplayResult {
                event_index: index,
                event_id: replay_event.event.id.to_string(),
                symbol: replay_event.event.symbol.to_string(),
                expected_decision: replay_event.expected_decision.clone(),
                actual_decision,
                matched,
                latency_snapshot,
                fault_applied: None, // Would be set by fault injector
            });
        }
        
        ReplayResult {
            decisions_match,
            events_processed: event_results.len(),
            buys,
            no_buys,
            event_results,
            fault_config: None,
            errors,
            duration: start.elapsed(),
        }
    }
    
    /// Get a quote for the given symbol.
    fn get_quote(&self, symbol: &Symbol) -> Option<Quote> {
        self.quote_provider.get_quote(symbol)
    }
    
    /// Get current position for a symbol (simplified - always None for now).
    fn get_position(&self, _symbol: &Symbol) -> Option<Position> {
        None
    }
    
    /// Check and apply faults for this event index.
    fn check_and_apply_faults(&self, event: &ReplayEvent, index: usize) -> Option<String> {
        // This would be expanded with actual fault injection logic
        None
    }
}

impl Default for ReplayRunner {
    fn default() -> Self {
        panic!("ReplayRunner requires explicit construction")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::replay::fixture::{ReplayFixture, FixtureBuilder, ReplayEvent};
    use crate::feeds::news::NewsEventBuilder;
    use crate::model::{Symbol, NewsCategory, Sentiment};
    
    #[test]
    fn runner_creation_works() {
        let fixture = ReplayFixture {
            metadata: Default::default(),
            events: vec![],
        };
        
        let evaluator = crate::strategy::Evaluator::new();
        let clock = crate::replay::clock::ReplayClock::new();
        let fault_injector = crate::replay::fault::FaultInjector::new();
        
        let runner = ReplayRunner::new(fixture, evaluator, clock, fault_injector);
        // Just verify it constructs
    }
}