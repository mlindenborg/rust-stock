//! Position management (spec §8, §11): the tracker holding open positions and the
//! fixed rules that close them.

pub mod deadline;
pub mod exit_clock;
pub mod exit_manager;
pub mod state_machine;

pub use deadline::{ExitDeadline, ExitDeadlines};
pub use exit_clock::{ExitClock, ManualExitClock, MonotonicExitClock};
pub use exit_manager::{ExitManager, ExitReason};
pub use state_machine::{OrderLifecycle, PositionTracker};
