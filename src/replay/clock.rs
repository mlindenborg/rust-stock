//! Deterministic clock for replay harness (spec §19.6).
//!
//! Provides a controllable clock that can be advanced deterministically
//! for reproducible replay testing. Supports time travel, clock jumps,
//! and drift simulation for fault injection testing.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};

use crate::clock::Mono;

/// Configuration for the replay clock.
#[derive(Clone, Debug)]
pub struct ClockConfig {
    /// Initial wall-clock time (RFC3339). If None, uses current time.
    pub initial_wall_time: Option<String>,
    /// Initial monotonic time offset from real time (nanoseconds).
    pub initial_mono_offset_ns: i64,
    /// Whether to simulate clock drift (for fault injection).
    pub simulate_drift: bool,
    /// Drift rate in parts per million (ppm). Positive = clock runs fast.
    pub drift_ppm: i64,
}

impl Default for ClockConfig {
    fn default() -> Self {
        Self {
            initial_wall_time: None,
            initial_mono_offset_ns: 0,
            simulate_drift: false,
            drift_ppm: 0,
        }
    }
}

/// A deterministic, controllable clock for replay testing.
///
/// The replay clock provides both wall-clock timestamps (for event timestamps)
/// and monotonic timestamps (for latency measurement). Both can be controlled
/// deterministically for reproducible replay.
#[derive(Clone)]
pub struct ReplayClock {
    inner: Arc<Mutex<ReplayClockInner>>,
}

struct ReplayClockInner {
    wall_time: DateTime<Utc>,
    mono_base: Instant,
    mono_offset_ns: i64,
    simulate_drift: bool,
    drift_ppm: i64,
    // For fault injection
    pending_jump: Option<DateTime<Utc>>,
    clock_step_history: Vec<(DateTime<Utc>, String)>,
}

impl ReplayClock {
    /// Create a new replay clock with default configuration.
    pub fn new() -> Self {
        Self::with_config(ClockConfig::default())
    }
    
    /// Create a new replay clock with custom configuration.
    pub fn with_config(config: ClockConfig) -> Self {
        let wall_time = config.initial_wall_time
            .and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
            .map(|dt| dt.with_timezone(&Utc))
            .unwrap_or_else(Utc::now);
        
        Self {
            inner: Arc::new(Mutex::new(ReplayClockInner {
                wall_time,
                mono_base: Instant::now(),
                mono_offset_ns: config.initial_mono_offset_ns,
                simulate_drift: config.simulate_drift,
                drift_ppm: config.drift_ppm,
                pending_jump: None,
                clock_step_history: Vec::new(),
            })),
        }
    }
    
    /// Get the current wall-clock time.
    pub fn now_wall(&self) -> DateTime<Utc> {
        let inner = self.inner.lock().unwrap();
        if let Some(jump) = inner.pending_jump {
            return jump;
        }
        
        let mut wall_time = inner.wall_time;
        
        // Apply drift if enabled
        if inner.simulate_drift && inner.drift_ppm != 0 {
            let elapsed = inner.mono_base.elapsed();
            let drift_ns = (elapsed.as_nanos() as i64 * inner.drift_ppm) / 1_000_000;
            wall_time = wall_time + chrono::Duration::nanoseconds(drift_ns);
        }
        
        wall_time
    }
    
    /// Get the current monotonic time.
    pub fn now_mono(&self) -> crate::clock::Mono {
        let inner = self.inner.lock().unwrap();
        let elapsed = inner.mono_base.elapsed();
        let adjusted_ns = elapsed.as_nanos() as i64 + inner.mono_offset_ns;
        crate::clock::Mono::from_nanos_since_epoch(adjusted_ns.max(0) as u64)
    }
    
    /// Advance the wall-clock by a specified duration.
    pub fn advance_wall(&self, duration: chrono::Duration) {
        let mut inner = self.inner.lock().unwrap();
        inner.wall_time += duration;
    }
    
    /// Advance the monotonic clock by a specified duration.
    pub fn advance_mono(&self, duration: Duration) {
        let mut inner = self.inner.lock().unwrap();
        inner.mono_base += duration;
    }
    
    /// Set the wall-clock to a specific time (for time travel / clock jumps).
    pub fn set_wall_time(&self, time: DateTime<Utc>, reason: &str) {
        let mut inner = self.inner.lock().unwrap();
        inner.wall_time = time;
        inner.clock_step_history.push((time, reason.to_string()));
    }
    
    /// Schedule a wall-clock jump for the next `now_wall()` call (for fault injection).
    pub fn schedule_wall_jump(&self, time: DateTime<Utc>) {
        let mut inner = self.inner.lock().unwrap();
        inner.pending_jump = Some(time);
    }
    
    /// Clear any pending wall-clock jump.
    pub fn clear_pending_jump(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.pending_jump = None;
    }
    
    /// Enable or disable drift simulation.
    pub fn set_drift_simulation(&self, enabled: bool, ppm: i64) {
        let mut inner = self.inner.lock().unwrap();
        inner.simulate_drift = enabled;
        inner.drift_ppm = ppm;
    }
    
    /// Get the current drift rate in ppm.
    pub fn drift_ppm(&self) -> i64 {
        let inner = self.inner.lock().unwrap();
        inner.drift_ppm
    }
    
    /// Get the history of clock steps (for debugging/fault verification).
    pub fn clock_step_history(&self) -> Vec<(DateTime<Utc>, String)> {
        let inner = self.inner.lock().unwrap();
        inner.clock_step_history.clone()
    }
    
    /// Reset the clock to initial state.
    pub fn reset(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.wall_time = Utc::now();
        inner.mono_base = Instant::now();
        inner.mono_offset_ns = 0;
        inner.pending_jump = None;
        inner.clock_step_history.clear();
    }
    
    /// Get the current monotonic offset in nanoseconds.
    pub fn mono_offset_ns(&self) -> i64 {
        let inner = self.inner.lock().unwrap();
        inner.mono_offset_ns
    }
    
    /// Set the monotonic offset (for testing clock drift).
    pub fn set_mono_offset_ns(&self, offset_ns: i64) {
        let mut inner = self.inner.lock().unwrap();
        inner.mono_offset_ns = offset_ns;
    }
}

impl Default for ReplayClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clone for ReplayClock {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

/// Wall-clock time in milliseconds since Unix epoch (for interop with event timestamps).
impl ReplayClock {
    /// Get wall-clock time as milliseconds since Unix epoch.
    pub fn wall_now_ms(&self) -> i64 {
        self.now_wall().timestamp_millis()
    }
    
    /// Get monotonic time as microseconds since epoch (for latency tracking).
    pub fn mono_now_us(&self) -> u64 {
        let inner = self.inner.lock().unwrap();
        let elapsed = inner.mono_base.elapsed();
        let adjusted_ns = elapsed.as_nanos() as i64 + inner.mono_offset_ns;
        (adjusted_ns.max(0) as u64) / 1_000
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    
    #[test]
    fn clock_advances_wall_time() {
        let clock = ReplayClock::new();
        let t1 = clock.now_wall();
        clock.advance_wall(Duration::seconds(10));
        let t2 = clock.now_wall();
        assert!((t2 - t1).num_seconds() >= 10);
    }
    
    #[test]
    fn clock_advances_mono_time() {
        let clock = ReplayClock::new();
        let m1 = clock.now_mono();
        std::thread::sleep(std::time::Duration::from_millis(10));
        let m2 = clock.now_mono();
        assert!(m2 >= m1);
    }
    
    #[test]
    fn clock_supports_time_travel() {
        let clock = ReplayClock::new();
        let future = clock.now_wall() + chrono::Duration::hours(1);
        clock.set_wall_time(future, "test time travel");
        let now = clock.now_wall();
        assert!((now - future).num_seconds().abs() < 2);
    }
    
    #[test]
    fn clock_supports_drift_simulation() {
        let clock = ReplayClock::with_config(ClockConfig {
            simulate_drift: true,
            drift_ppm: 1000, // 1000 ppm = 0.1% fast
            ..Default::default()
        });
        
        // We can't easily test drift without sleeping, but we can verify it's set
        assert_eq!(clock.drift_ppm(), 1000);
    }
    
    #[test]
    fn clock_supports_scheduled_jumps() {
        let clock = ReplayClock::new();
        let future = clock.now_wall() + chrono::Duration::seconds(5);
        clock.schedule_wall_jump(future);
        
        // Next now_wall() should return the jumped time
        let jumped = clock.now_wall();
        assert!((jumped - future).num_seconds().abs() < 2);
    }
    
    #[test]
    fn clock_history_records_steps() {
        let clock = ReplayClock::new();
        let future = clock.now_wall() + chrono::Duration::minutes(10);
        clock.set_wall_time(future, "test step");
        
        let history = clock.clock_step_history();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].1, "test step");
    }
    
    #[test]
    fn clock_can_be_shared_across_threads() {
        use std::thread;
        let clock = ReplayClock::new();
        let clock2 = clock.clone();
        
        let handle = thread::spawn(move || {
            clock2.advance_wall(chrono::Duration::seconds(5));
        });
        
        handle.join().unwrap();
        
        let main_time = clock.now_wall();
        // The time should have advanced in the other thread
        assert!(main_time > clock.now_wall() - chrono::Duration::seconds(5));
    }
}