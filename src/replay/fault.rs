//! Fault injection framework for replay harness (spec §13, §14).
//!
//! Provides controlled fault injection for testing fail-closed behavior:
//! - Duplicate events
//! - Out-of-order event arrival
//! - Stale quotes
//! - Feed disconnects
//! - Clock jumps
//! - Writer failures

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Duration, Utc};
use uuid::Uuid;

use crate::model::{NewsEvent, Symbol, Quote};
use crate::replay::fixture::ReplayEvent;
use crate::replay::clock::ReplayClock;

/// Types of faults that can be injected during replay.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FaultType {
    /// Inject duplicate events at specified indices.
    DuplicateEvents {
        /// Indices of events to duplicate (0-based).
        indices: Vec<usize>,
        /// Number of times to duplicate each event.
        count: usize,
    },
    /// Reorder events by swapping positions.
    OutOfOrder {
        /// Pairs of indices to swap (from, to).
        swaps: Vec<(usize, usize)>,
    },
    /// Make quotes stale by adding age.
    StaleQuotes {
        /// Age to add to quotes in milliseconds.
        staleness_ms: u64,
        /// Symbols to affect (empty = all).
        symbols: Vec<String>,
    },
    /// Simulate feed disconnect for a duration.
    FeedDisconnect {
        /// Duration of disconnect.
        duration: Duration,
        /// When to trigger (event index).
        trigger_at: usize,
    },
    /// Inject a clock jump at a specific point.
    ClockJump {
        /// When to trigger (event index).
        trigger_at: usize,
        /// Amount to jump forward (or backward if negative).
        jump: chrono::Duration,
    },
    /// Simulate writer failure for audit store.
    WriterFailure {
        /// When to trigger (event index).
        trigger_at: usize,
        /// Duration of failure.
        duration: Duration,
    },
    /// Inject a network partition (quote feed delay).
    NetworkPartition {
        /// When to trigger (event index).
        trigger_at: usize,
        /// Duration of partition.
        duration: Duration,
        /// Additional latency to add (ms).
        added_latency_ms: u64,
    },
    /// Corrupt a specific event's data.
    EventCorruption {
        /// Index of event to corrupt.
        index: usize,
        /// Type of corruption.
        corruption_type: CorruptionType,
    },
}

/// Types of event corruption.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CorruptionType {
    /// Change the symbol to an unknown one.
    UnknownSymbol,
    /// Set sentiment to neutral.
    NeutralSentiment,
    /// Set confidence to very low.
    LowConfidence,
    /// Remove the symbol entirely.
    MissingSymbol,
    /// Set published_at to far future.
    FutureTimestamp,
    /// Set published_at to far past.
    PastTimestamp,
}

/// Configuration for fault injection.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FaultConfig {
    /// Unique identifier for this fault configuration.
    pub id: String,
    /// Human-readable description.
    pub description: String,
    /// The faults to inject.
    pub faults: Vec<FaultType>,
    /// Whether this is a "recovery" test (fault injected, then removed).
    pub with_recovery: bool,
    /// How many times to repeat the fault sequence.
    pub repeat: usize,
}

impl Default for FaultConfig {
    fn default() -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            description: String::new(),
            faults: Vec::new(),
            with_recovery: false,
            repeat: 1,
        }
    }
}

/// Tracks the state of active fault injections.
#[derive(Clone, Debug, Default)]
struct FaultState {
    active_faults: HashMap<String, FaultInstance>,
    event_counter: usize,
    quote_overrides: HashMap<String, QuoteOverride>,
    writer_failed: bool,
    writer_failure_until: Option<chrono::DateTime<Utc>>,
}

#[derive(Clone, Debug)]
struct FaultInstance {
    fault_type: FaultType,
    remaining_repeats: usize,
    triggered: bool,
}

#[derive(Clone, Debug)]
struct QuoteOverride {
    staleness_ms: u64,
    added_latency_ms: u64,
    expires_at: Option<chrono::DateTime<Utc>>,
}

/// Fault injector for replay harness.
#[derive(Clone)]
pub struct FaultInjector {
    inner: Arc<Mutex<FaultState>>,
    enabled: bool,
}

impl FaultInjector {
    /// Create a new fault injector.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(FaultState::default())),
            enabled: true,
        }
    }
    
    /// Enable or disable all fault injection.
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }
    
    /// Check if fault injection is enabled.
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }
    
    /// Enable a fault configuration.
    pub fn enable(&mut self, config: crate::replay::FaultConfig) {
        let mut state = self.inner.lock().unwrap();
        for fault in &config.faults {
            let key = format!("{:?}", fault);
            state.active_faults.insert(key.clone(), FaultInstance {
                fault_type: fault.clone(),
                remaining_repeats: config.repeat,
                triggered: false,
            });
        }
    }
    
    /// Disable all faults.
    pub fn disable_all(&mut self) {
        let mut state = self.inner.lock().unwrap();
        state.active_faults.clear();
        state.quote_overrides.clear();
        state.writer_failed = false;
        state.writer_failure_until = None;
    }
    
    /// Process an event through the fault injector.
    /// Returns the possibly modified event, or None if the event should be dropped.
    pub fn process_event(&mut self, event: &ReplayEvent, event_index: usize) -> Option<ReplayEvent> {
        if !self.enabled {
            return Some(event.clone());
        }
        
        let mut state = self.inner.lock().unwrap();
        state.event_counter = event_index;
        
        // Check for event corruption
        if let Some(corrupted) = Self::apply_corruption(&mut state, event, event_index) {
            return Some(corrupted);
        }
        
        // Check for duplicate events
        if Self::should_duplicate(&state, event_index) {
            // Return the event multiple times by marking for re-processing
            // This is handled at the runner level
        }
        
        Some(event.clone())
    }
    
    /// Apply corruption to an event if a corruption fault is active.
    fn apply_corruption(state: &mut FaultState, event: &ReplayEvent, index: usize) -> Option<ReplayEvent> {
        for (key, instance) in &state.active_faults {
            if let FaultType::EventCorruption { index: target_index, corruption_type } = &instance.fault_type {
                if *target_index == index {
                    let mut corrupted = event.clone();
                    match corruption_type {
                        CorruptionType::UnknownSymbol => {
                            corrupted.event.symbol = "UNKNOWN".parse().unwrap();
                        }
                        CorruptionType::NeutralSentiment => {
                            corrupted.event.sentiment = crate::model::Sentiment::Neutral;
                            corrupted.event.sentiment_score = 0.0;
                        }
                        CorruptionType::LowConfidence => {
                            corrupted.event.confidence = 0.1;
                        }
                        CorruptionType::MissingSymbol => {
                            // Can't really remove symbol from struct, but we can mark it
                            corrupted.event.symbol = "".parse().unwrap();
                        }
                        CorruptionType::FutureTimestamp => {
                            corrupted.event.published_at = chrono::Utc::now() + chrono::Duration::days(365);
                        }
                        CorruptionType::PastTimestamp => {
                            corrupted.event.published_at = chrono::Utc::now() - chrono::Duration::days(365);
                        }
                    }
                    return Some(corrupted);
            }
        }
        None
    }
    
    /// Check if event should be duplicated.
    fn should_duplicate(state: &FaultState, index: usize) -> bool {
        for instance in state.active_faults.values() {
            if let FaultType::DuplicateEvents { indices, count } = &instance.fault_type {
                if indices.contains(&index) {
                    return true;
                }
            }
        }
        false
    }
    
    /// Get the list of duplicate events to inject at this index.
    pub fn get_duplicates(&self, index: usize) -> Vec<ReplayEvent> {
        let state = self.inner.lock().unwrap();
        let mut duplicates = Vec::new();
        
        for instance in state.active_faults.values() {
            if let FaultType::DuplicateEvents { indices, count } = &instance.fault_type {
                if indices.contains(&index) {
                    // We need the original event to duplicate - this is handled at runner level
                    // Return empty here, runner handles actual duplication
                }
            }
        }
        duplicates
    }
    
    /// Check if a quote should be made stale.
    pub fn apply_quote_staleness(&self, symbol: &str, quote: &mut Quote) -> bool {
        let state = self.inner.lock().unwrap();
        
        if let Some(override_) = state.quote_overrides.get(symbol) {
            // Add staleness to quote timestamp
            if override_.staleness_ms > 0 {
                // We can't modify the quote's timestamp directly since it's immutable
                // This would need to be handled by creating a new quote
            }
            true
        } else {
            false
        }
    }
    
    /// Check if writer should fail.
    pub fn should_writer_fail(&self) -> bool {
        let state = self.inner.lock().unwrap();
        if state.writer_failed {
            if let Some(until) = state.writer_failure_until {
                if chrono::Utc::now() > until {
                    return false; // Failure period expired
                }
            }
            return true;
        }
        false
    }
    
    /// Trigger a writer failure for a duration.
    pub fn trigger_writer_failure(&self, duration: Duration) {
        let mut state = self.inner.lock().unwrap();
        state.writer_failed = true;
        state.writer_failure_until = Some(chrono::Utc::now() + duration);
    }
    
    /// Inject a network partition (add latency to quotes).
    pub fn inject_network_partition(&self, symbol: &str, duration: Duration, added_latency_ms: u64) {
        let mut state = self.inner.lock().unwrap();
        let expires_at = Some(chrono::Utc::now() + duration);
        state.quote_overrides.insert(symbol.to_string(), crate::replay::fault::QuoteOverride {
            staleness_ms: 0,
            added_latency_ms,
            expires_at,
        });
    }
    
    /// Get current event counter.
    pub fn event_counter(&self) -> usize {
        self.inner.lock().unwrap().event_counter
    }
    
    /// Reset all fault state.
    pub fn reset(&self) {
        let mut state = self.inner.lock().unwrap();
        state.active_faults.clear();
        state.quote_overrides.clear();
        state.writer_failed = false;
        state.writer_failure_until = None;
    }
    
    /// Check if any faults are currently active.
    pub fn has_active_faults(&self) -> bool {
        let state = self.inner.lock().unwrap();
        !state.active_faults.is_empty() || state.writer_failed || !state.quote_overrides.is_empty()
    }
}

impl Default for FaultInjector {
    fn default() -> Self {
        Self::new()
    }
}

/// Pre-defined fault configurations for common test scenarios.
pub mod presets {
    use super::*;
    
    /// Duplicate the first 3 events once each.
    pub fn duplicate_first_three() -> FaultConfig {
        FaultConfig {
            id: "duplicate_first_three".to_string(),
            description: "Duplicate first 3 events to test deduplication".to_string(),
            faults: vec![FaultType::DuplicateEvents {
                indices: vec![0, 1, 2],
                count: 1,
            }],
            with_recovery: false,
            repeat: 1,
        }
    }
    
    /// Swap events 1 and 2 (out of order).
    pub fn swap_events_1_and_2() -> FaultConfig {
        FaultConfig {
            id: "swap_1_2".to_string(),
            description: "Swap events at indices 1 and 2".to_string(),
            faults: vec![FaultType::OutOfOrder {
                swaps: vec![(1, 2)],
            }],
            with_recovery: false,
            repeat: 1,
        }
    }
    
    /// Make all quotes stale by 10 seconds.
    pub fn stale_quotes_10s() -> FaultConfig {
        FaultConfig {
            id: "stale_quotes_10s".to_string(),
            description: "Make all quotes 10 seconds stale".to_string(),
            faults: vec![FaultType::StaleQuotes {
                staleness_ms: 10_000,
                symbols: vec![],
            }],
            with_recovery: false,
            repeat: 1,
        }
    }
    
    /// Simulate feed disconnect for 5 seconds at event 10.
    pub fn feed_disconnect_5s_at_10() -> FaultConfig {
        FaultConfig {
            id: "feed_disconnect_5s_at_10".to_string(),
            description: "Feed disconnect for 5 seconds at event 10".to_string(),
            faults: vec![FaultType::FeedDisconnect {
                duration: chrono::Duration::seconds(5),
                trigger_at: 10,
            }],
            with_recovery: true,
            repeat: 1,
        }
    }
    
    /// Inject a 1-hour clock jump forward at event 5.
    pub fn clock_jump_1h_at_5() -> FaultConfig {
        FaultConfig {
            id: "clock_jump_1h_at_5".to_string(),
            description: "1-hour clock jump forward at event 5".to_string(),
            faults: vec![FaultType::ClockJump {
                trigger_at: 5,
                jump: chrono::Duration::hours(1),
            }],
            with_recovery: false,
            repeat: 1,
        }
    }
    
    /// Writer failure for 30 seconds at event 3.
    pub fn writer_failure_30s_at_3() -> FaultConfig {
        FaultConfig {
            id: "writer_failure_30s_at_3".to_string(),
            description: "Writer failure for 30s at event 3".to_string(),
            faults: vec![FaultType::WriterFailure {
                trigger_at: 3,
                duration: chrono::Duration::seconds(30),
            }],
            with_recovery: true,
            repeat: 1,
        }
    }
    
    /// Corrupt event 2 with unknown symbol.
    pub fn corrupt_event_2_unknown_symbol() -> FaultConfig {
        FaultConfig {
            id: "corrupt_event_2".to_string(),
            description: "Corrupt event 2 with unknown symbol".to_string(),
            faults: vec![FaultType::EventCorruption {
                index: 2,
                corruption_type: CorruptionType::UnknownSymbol,
            }],
            with_recovery: false,
            repeat: 1,
        }
    }
    
    /// All faults combined for stress testing.
    pub fn all_faults() -> FaultConfig {
        FaultConfig {
            id: "all_faults".to_string(),
            description: "All fault types combined".to_string(),
            faults: vec![
                FaultType::DuplicateEvents { indices: vec![0], count: 1 },
                FaultType::OutOfOrder { swaps: vec![(1, 2)] },
                FaultType::StaleQuotes { staleness_ms: 5000, symbols: vec![] },
                FaultType::FeedDisconnect { duration: chrono::Duration::seconds(2), trigger_at: 5 },
                FaultType::ClockJump { trigger_at: 3, jump: chrono::Duration::minutes(10) },
                FaultType::WriterFailure { trigger_at: 2, duration: chrono::Duration::seconds(10) },
                FaultType::EventCorruption { index: 4, corruption_type: CorruptionType::UnknownSymbol },
            ],
            with_recovery: true,
            repeat: 1,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feeds::news::NewsEventBuilder;
    use crate::model::Symbol;
    
    #[test]
    fn fault_injector_creation() {
        let injector = FaultInjector::new();
        assert!(injector.is_enabled());
    }
    
    #[test]
    fn fault_injector_enable_disable() {
        let mut injector = FaultInjector::new();
        injector.disable_all();
        assert!(!injector.has_active_faults());
        
        injector.enable(presets::duplicate_first_three());
        assert!(injector.has_active_faults());
        
        injector.disable_all();
        assert!(!injector.has_active_faults());
    }
    
    #[test]
    fn fault_presets_work() {
        let config = presets::duplicate_first_three();
        assert_eq!(config.faults.len(), 1);
        
        let config = presets::all_faults();
        assert_eq!(config.faults.len(), 7);
    }
    
    #[test]
    fn event_corruption_preset() {
        let config = presets::corrupt_event_2_unknown_symbol();
        assert_eq!(config.faults.len(), 1);
        
        if let FaultType::EventCorruption { index, corruption_type } = &config.faults[0] {
            assert_eq!(*index, 2);
            assert_eq!(*corruption_type, CorruptionType::UnknownSymbol);
        }
    }
}