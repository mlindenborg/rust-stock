//! Operational state for the IB Gateway path (SS-61).
//!
//! One thing lives here: the **maintenance window**. IB Gateway restarts daily
//! and asks for a fresh two-factor login about once a week, and the engine must
//! not have new positions in flight across those events.
//!
//! The window is a gate on new positions only. Open positions and their exits
//! keep running: a maintenance window must never strand an open position, and
//! the runbook's quiet-period check is on *new* entries, not on unwinding.
//!
//! TWS connection-message handling (1100 / 1101 / 1102) deliberately does not
//! live here yet. It belongs to SS-60, the adapter story, because that is where
//! it gets a real caller; building it now would be structure with no user.

pub mod maintenance;

pub use maintenance::MaintenanceWindow;
