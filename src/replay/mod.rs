//! Replay harness for deterministic strategy evaluation (spec §13 Phase 2, §19.6).
//!
//! This module provides:
//! - Fixture loading from JSON Lines format
//! - Deterministic clock injection for reproducible replay
//! - Replay runner that rebuilds decisions and compares with recorded outputs
//! - Fault injection framework for testing fail-closed behavior

pub mod fixture;
pub mod runner;
pub mod fault;
pub mod clock;

pub use fixture::{ReplayFixture, ReplayEvent, load_fixture, parse_fixture, FixtureBuilder, FixtureMetadata, group_events_by_symbol, split_fixture_by_time, load_fixture_validated};
pub use runner::{ReplayRunner, ReplayConfig, ReplayResult, EventReplayResult, QuoteProvider, DefaultQuoteProvider, ReplayError};
pub use fault::{FaultInjector, FaultConfig, FaultType, CorruptionType, FaultState, presets};
pub use clock::{ReplayClock, ClockConfig};

use crate::strategy::{Evaluator, EvaluatorThresholds, EventFilter};
use crate::model::{NewsEvent, Symbol, Quote, Position, OrderSide};
use crate::feeds::market_data::InMemoryQuoteProvider;
use crate::telemetry::metrics::LatencySnapshot;
use crate::replay::fixture::{ReplayFixture, ReplayEvent};
use crate::replay::fault::{FaultInjector, FaultConfig, FaultType};
use crate::replay::clock::{ReplayClock, ClockConfig};
use crate::telemetry::metrics::LatencySnapshot;
use crate::strategy::{Evaluator, EvaluatorThresholds, EventFilter};
use crate::model::{NewsEvent, Symbol, Quote, Position, OrderSide};
use crate::feeds::market_data::InMemoryQuoteProvider;
use crate::replay::fixture::{ReplayFixture, ReplayEvent};
use crate::replay::fault::{FaultInjector, FaultConfig, FaultType};
use crate::replay::clock::{ReplayClock, ClockConfig};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// High-level replay harness that combines fixture loading, deterministic replay,
/// and fault injection into a single test harness.
pub struct ReplayHarness {
    fixture: ReplayFixture,
    evaluator: Evaluator,
    clock: ReplayClock,
    fault_injector: FaultInjector,
}

impl ReplayHarness {
    /// Create a new replay harness from a fixture file.
    pub fn new(fixture_path: &Path) -> Result<Self, ReplayError> {
        let fixture = fixture::load_fixture(fixture_path)?;
        let evaluator = Evaluator::new()
            .with_thresholds(EvaluatorThresholds::default())
            .with_filter(EventFilter::default());
        let clock = ReplayClock::new();
        let fault_injector = FaultInjector::new();
        
        Ok(Self {
            fixture,
            evaluator,
            clock,
            fault_injector,
        })
    }
    
    /// Create a replay harness with custom evaluator configuration.
    pub fn with_evaluator(fixture_path: &Path, evaluator: Evaluator) -> Result<Self, ReplayError> {
        let fixture = fixture::load_fixture(fixture_path)?;
        let clock = ReplayClock::new();
        let fault_injector = FaultInjector::new();
        
        Ok(Self {
            fixture,
            evaluator,
            clock,
            fault_injector,
        })
    }
    
    /// Run the replay without fault injection, returning deterministic results.
    pub fn run_deterministic(&mut self) -> runner::ReplayResult {
        self.fault_injector.disable_all();
        self.runner().run()
    }
    
    /// Run the replay with specific fault injection enabled.
    pub fn run_with_fault(&mut self, fault_config: FaultConfig) -> runner::ReplayResult {
        self.fault_injector.enable(fault_config);
        self.runner().run()
    }
    
    /// Get a reference to the fault injector for advanced configuration.
    pub fn fault_injector(&mut self) -> &mut FaultInjector {
        &mut self.fault_injector
    }
    
    /// Get a reference to the replay clock for time control.
    pub fn clock(&mut self) -> &mut ReplayClock {
        &mut self.clock
    }
    
    /// Create a replay runner with current configuration.
    fn runner(&self) -> ReplayRunner {
        ReplayRunner::new(
            self.fixture.clone(),
            self.evaluator.clone(),
            self.clock.clone(),
            self.fault_injector.clone(),
        )
    }
    
    /// Run a full session with multiple fault injections and collect all results.
    pub fn run_suite(&mut self, fault_configs: Vec<FaultConfig>) -> Vec<runner::ReplayResult> {
        let mut results = Vec::new();
        
        // Run baseline (no faults)
        results.push(self.run_deterministic());
        
        // Run each fault configuration
        for config in fault_configs {
            results.push(self.run_with_fault(config));
        }
        
        results
    }
}

/// Result of a single replay run.
#[derive(Clone, Debug)]
pub struct ReplayResult {
    /// Whether the replay matched expected decisions (for deterministic runs).
    pub decisions_match: bool,
    /// Number of events processed.
    pub events_processed: usize,
    /// Number of BUY decisions.
    pub buys: usize,
    /// Number of NO-BUY decisions.
    pub no_buys: usize,
    /// Detailed per-event comparison results.
    pub event_results: Vec<runner::EventReplayResult>,
    /// Fault configuration used (if any).
    pub fault_config: Option<FaultConfig>,
    /// Any errors encountered during replay.
    pub errors: Vec<String>,
}

/// Result for a single event in the replay.
#[derive(Clone, Debug)]
pub struct EventReplayResult {
    pub event_id: String,
    pub symbol: String,
    pub expected_decision: Option<String>,
    pub actual_decision: String,
    pub matched: bool,
    pub latency_snapshot: Option<LatencySnapshot>,
    pub fault_applied: Option<String>,
}

/// Errors that can occur during replay.
#[derive(Debug, thiserror::Error)]
pub enum ReplayError {
    #[error("fixture load failed: {0}")]
    FixtureLoad(#[from] std::io::Error),
    #[error("fixture parse failed: {0}")]
    FixtureParse(#[from] serde_json::Error),
    #[error("evaluation error: {0}")]
    Evaluation(String),
    #[error("clock error: {0}")]
    Clock(String),
    #[error("fault injection error: {0}")]
    FaultInjection(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feeds::news::NewsEventBuilder;
    use crate::model::Symbol;
    use std::path::PathBuf;
    
    #[test]
    fn harness_creation_works() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("data/fixtures/strategy_replay.jsonl");
        let harness = ReplayHarness::new(&path);
        assert!(harness.is_ok());
    }
}