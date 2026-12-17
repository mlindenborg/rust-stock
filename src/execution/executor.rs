//! The execution task: one worker that owns the venue (handover 2 T6, story
//! SS-49).
//!
//! The ticket asks for one specific thing: order intents go on a bounded channel
//! to *an execution task that owns the broker connection*. That ownership is the
//! whole point. A task holding a submit closure is not an owner - it cannot
//! cancel, it cannot report the venue's availability, and the moment the venue
//! needs reconnecting the task has nothing to reconnect. So this type holds an
//! `Arc<dyn Broker>` and an [`OrderManager`] built on it, and nothing else may
//! submit.
//!
//! ## Why the decision stage never awaits
//!
//! The engine's loop used to call `consider_exits(...).await` and
//! `submit_buy(...).await` inside `while let Some(event) = news_rx.recv().await`,
//! so one broker round trip stalled every later event (handover 2 P0-8). With
//! this task, the decision stage forms an intent and sends it. The send is the
//! only await, and a bounded channel that is full is a decision the decision
//! stage makes in microseconds.
//!
//! ## Exit before entry, always
//!
//! One worker, two lanes, and the drain order is exit-then-entry on every pass.
//! A separate queue per lane would let the scheduler decide which one runs
//! first, and the scheduler is not where that decision belongs.

use std::sync::Arc;

use tokio::sync::mpsc;

use super::broker::{Broker, BrokerError};
use super::intent::{Ack, Intent};
use super::order_manager::OrderManager;

/// Where an ack goes when the venue has answered.
pub type AckTx = mpsc::Sender<Ack>;

/// Where an intent goes when the decision stage has formed one.
pub type IntentTx = mpsc::Sender<Intent>;

/// The execution task: the only thing that talks to the venue.
pub struct ExecutionTask {
    broker: Arc<dyn Broker>,
    orders: OrderManager<Arc<dyn Broker>>,
    /// Depth of the bounded intent channel this task drains.
    depth: usize,
}

impl ExecutionTask {
    /// An execution task over a venue, draining lanes of a given depth.
    ///
    /// Depth is a real bound, not a hint. A lane that is full makes the
    /// decision stage hand the intent back, and the caller returns the
    /// reservation rather than abandoning it inside a queue nobody drains.
    #[must_use]
    pub fn new(broker: Arc<dyn Broker>, depth: usize) -> Self {
        Self {
            orders: OrderManager::new(Arc::clone(&broker)),
            broker,
            depth: depth.max(1),
        }
    }

    /// The venue this task submits to.
    #[must_use]
    pub fn broker_name(&self) -> &str {
        self.broker.name()
    }

    /// The bounded lane depth this task drains.
    #[must_use]
    pub const fn depth(&self) -> usize {
        self.depth
    }

    /// Submit one intent and produce the ack that goes back.
    ///
    /// The one place a venue is touched. A venue error becomes a failed ack
    /// rather than a panic or a swallowed result: the decision stage needs it to
    /// break the circuit and to return the reservation.
    async fn submit(&mut self, intent: Intent) -> Ack {
        let lane = intent.lane;
        let notional = intent.notional;
        let order_id = intent.order.id;

        match self.orders.submit(intent.order).await {
            Ok(ack) => Ack::accepted(ack, notional, lane),
            // A venue *refusal* is an answer: the venue looked at the order and
            // said no, so nothing was bought and the reservation is safe to
            // release. Mapping it onto the unanswered path would hold cash for an
            // order the venue explicitly declined.
            Err(BrokerError::Rejected(message)) => Ack::refused(order_id, notional, lane, message),
            // Everything else means the venue never answered: the order may or
            // may not exist, so the reservation must stay held (SS-46).
            Err(err) => Ack::unanswered(order_id, notional, lane, err.to_string()),
        }
    }
    /// The task's loop: drain the exit lane first, on every pass.
    ///
    /// `try_recv` on the exit lane before the `select!` is what implements the
    /// priority. Without it a `select!` would pick whichever branch the runtime
    /// happened to poll first, and the ordering the ticket asks to be provable
    /// would be a property of the scheduler.
    async fn run(
        mut self,
        mut exits: mpsc::Receiver<Intent>,
        mut entries: mpsc::Receiver<Intent>,
        acks: AckTx,
    ) {
        loop {
            let intent = match exits.try_recv() {
                Ok(intent) => Some(intent),
                Err(mpsc::error::TryRecvError::Empty) => {
                    tokio::select! {
                        Some(intent) = exits.recv() => Some(intent),
                        Some(intent) = entries.recv() => Some(intent),
                        else => break,
                    }
                }
                // Both lanes closed and both empty.
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    if let Some(intent) = entries.recv().await {
                        Some(intent)
                    } else {
                        break;
                    }
                }
            };

            let Some(intent) = intent else { break };
            let ack = self.submit(intent).await;
            if acks.send(ack).await.is_err() {
                // The decision stage is gone. There is nobody to tell, and the
                // reservation it holds will be returned when the engine is
                // dropped, so stop rather than spinning against a closed queue.
                break;
            }
        }
    }
}

/// The live end of an [`ExecutionTask`].
///
/// Held by the decision stage. Dropping it closes both lanes, and the task exits
/// when both are closed and empty - which is what makes a clean shutdown a drop
/// rather than a second mechanism.
pub struct ExecutionHandle {
    entry_lane: IntentTx,
    exit_lane: IntentTx,
    acks: mpsc::Receiver<Ack>,
}

impl ExecutionHandle {
    /// Queue an entry intent.
    ///
    /// # Errors
    ///
    /// Returns the intent back when the lane is full or closed. A caller that
    /// cannot send must return the reservation rather than abandoning it inside
    /// a queue nobody will drain.
    pub async fn send_entry(&self, intent: Intent) -> Result<(), Intent> {
        self.entry_lane.send(intent).await.map_err(|err| err.0)
    }

    /// Queue an entry intent without waiting for a slot.
    ///
    /// The bounded lane may be full, and a full lane is a decision the decision
    /// stage makes in microseconds: hand the intent straight back so the
    /// reservation can be returned, rather than awaiting a slot that depends on a
    /// venue the decision stage is not allowed to wait for.
    pub fn try_send_entry(&self, intent: Intent) -> Result<(), Intent> {
        self.entry_lane
            .try_send(intent)
            .map_err(|err| err.into_inner())
    }

    /// Queue an exit intent without waiting, on the lane that drains first.
    pub fn try_send_exit(&self, intent: Intent) -> Result<(), Intent> {
        self.exit_lane
            .try_send(intent)
            .map_err(|err| err.into_inner())
    }
    /// Queue an exit intent, on the lane that drains first.
    ///
    /// # Errors
    ///
    /// Returns the intent back, as [`Self::send_entry`] does.
    pub async fn send_exit(&self, intent: Intent) -> Result<(), Intent> {
        self.exit_lane.send(intent).await.map_err(|err| err.0)
    }

    /// The next ack the venue produced.
    pub async fn next_ack(&mut self) -> Option<Ack> {
        self.acks.recv().await
    }

    /// Take the ack stream out, closing both lanes behind it.
    ///
    /// Callers do this when the decision stage is finished: dropping the live
    /// end closes the lanes, the worker drains what it holds and exits, and the
    /// ack channel it owned closes behind it. That is what makes a shutdown
    /// terminate without a timeout - and a shutdown that needs a timeout is a
    /// shutdown that will one day hang.
    ///
    /// The decision loop calls this before taking its next event: an ack that
    /// lands late is a position that opens late and a governor slot that frees
    /// late, and a loop that only drains acks when it has nothing better to do
    /// starves them for exactly as long as the news feed is busy.
    pub fn try_next_ack(&mut self) -> Option<Ack> {
        self.acks.try_recv().ok()
    }
    #[must_use]
    pub fn into_acks(mut self) -> mpsc::Receiver<Ack> {
        std::mem::replace(&mut self.acks, mpsc::channel::<Ack>(1).1)
    }
}

impl ExecutionTask {
    /// Start the task and hand back its live end.
    pub fn spawn(self) -> ExecutionHandle {
        let (entry_tx, entry_rx) = mpsc::channel::<Intent>(self.depth);
        let (exit_tx, exit_rx) = mpsc::channel::<Intent>(self.depth);
        let (ack_tx, ack_rx) = mpsc::channel::<Ack>(self.depth);

        tokio::spawn(self.run(exit_rx, entry_rx, ack_tx));
        ExecutionHandle {
            entry_lane: entry_tx,
            exit_lane: exit_tx,
            acks: ack_rx,
        }
    }
}
#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::time::Duration;

    use async_trait::async_trait;
    use tokio::sync::Semaphore;

    use crate::model::{Order, OrderAck, OrderSide, OrderType, Symbol};
    use uuid::Uuid;

    use super::super::broker::{Broker, BrokerError};
    use super::super::intent::{Ack, Intent, Lane};
    use super::ExecutionTask;

    /// A venue that records the order it was handed, and waits for a permit
    /// before answering any of them.
    ///
    /// The gate is what makes the ordering test meaningful: while it is shut, no
    /// submission completes, so both lanes fill and the recorded order is purely
    /// the drain order rather than a race between two sends.
    ///
    /// A semaphore rather than a barrier, because a barrier only holds one
    /// submission at a time and the rest would queue behind it - the count would
    /// never be reached and the test would hang rather than fail. A semaphore
    /// holds every waiter and releases exactly the number the test names.
    #[derive(Debug)]
    struct GatedBroker {
        /// Held with zero permits while the test fills the lanes.
        gate: Arc<Semaphore>,
        seen: Arc<Mutex<Vec<Uuid>>>,
    }

    #[async_trait]
    impl Broker for GatedBroker {
        fn name(&self) -> &str {
            "gated"
        }

        async fn submit_order(&self, order: &Order) -> Result<OrderAck, BrokerError> {
            self.gate
                .acquire()
                .await
                .expect("gate is never closed")
                .forget();
            self.seen.lock().expect("order log poisoned").push(order.id);
            Ok(OrderAck {
                order_id: order.id,
                broker_order_id: None,
                accepted: true,
                filled_quantity: order.quantity,
                fill_price: Some(10.0),
                message: "filled".to_string(),
            })
        }

        async fn cancel_order(&self, _order_id: Uuid) -> Result<(), BrokerError> {
            Ok(())
        }

        fn fill_price(&self, _order: &Order, reference_price: f64) -> f64 {
            reference_price
        }
    }

    fn order(id: u128, side: OrderSide) -> Order {
        Order {
            id: Uuid::from_u128(id),
            symbol: Symbol::from_registered("NOVO-B").expect("registered symbol"),
            side,
            r#type: OrderType::Market,
            quantity: 10,
            triggered_by: "test".to_string(),
            created_at: chrono::Utc::now(),
        }
    }

    fn intent(id: u128, side: OrderSide, lane: Lane) -> Intent {
        Intent {
            order: order(id, side),
            notional: 100.0,
            lane,
        }
    }

    const ENTRIES: u128 = 10;
    const EXITS: u128 = 5;

    /// AC3: exits are demonstrably ordered ahead of entries under contention.
    ///
    /// Both lanes are filled while the venue is shut, so the recorded order is
    /// the drain order and nothing else. This is the sole gate on the
    /// exit-priority requirement, which is why it runs against the real task and
    /// the real channels rather than against a helper somebody could invert by
    /// eye.
    #[tokio::test]
    async fn exits_are_ordered_ahead_of_entries_under_contention() {
        let gate = Arc::new(Semaphore::new(0));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let broker = Arc::new(GatedBroker {
            gate: Arc::clone(&gate),
            seen: Arc::clone(&seen),
        });

        let mut handle = ExecutionTask::new(broker, 64).spawn();

        // Fill both lanes while the venue is shut. Every send is awaited with a
        // timeout so a bug fails the test instead of hanging it.
        for index in 0..ENTRIES {
            tokio::time::timeout(
                Duration::from_secs(2),
                handle.send_entry(intent(index, OrderSide::Buy, Lane::Entry)),
            )
            .await
            .expect("the entry lane has room")
            .expect("the entry lane accepts the intent");
        }
        for index in 100..(100 + EXITS) {
            tokio::time::timeout(
                Duration::from_secs(2),
                handle.send_exit(intent(index, OrderSide::Sell, Lane::Exit)),
            )
            .await
            .expect("the exit lane has room")
            .expect("the exit lane accepts the intent");
        }

        // Every submission is parked at the gate. Release exactly as many.
        gate.add_permits((ENTRIES + EXITS) as usize);

        let mut acks = 0;
        while acks < (ENTRIES + EXITS) {
            let ack = tokio::time::timeout(Duration::from_secs(2), handle.next_ack())
                .await
                .expect("an ack arrives for every intent");
            let Some(ack) = ack else { break };
            assert!(ack.is_accepted(), "a gated venue accepts everything");
            acks += 1;
        }
        assert_eq!(acks, ENTRIES + EXITS, "every intent must produce an ack");

        let seen = seen.lock().expect("order log poisoned");
        let ids: Vec<u128> = seen.iter().map(Uuid::as_u128).collect();
        let entries: Vec<u128> = ids.iter().copied().filter(|id| *id < ENTRIES).collect();
        let exits: Vec<u128> = ids.iter().copied().filter(|id| *id >= 100).collect();

        assert_eq!(
            exits.len(),
            EXITS as usize,
            "every exit must reach the venue"
        );
        assert_eq!(
            entries.len(),
            ENTRIES as usize,
            "every entry must reach the venue"
        );

        let last_exit = ids.iter().rposition(|id| *id >= 100).expect("five exits");
        let first_entry = ids
            .iter()
            .position(|id| *id < ENTRIES)
            .expect("ten entries");
        assert!(
            last_exit < first_entry,
            "every exit must precede every entry: {seen:?}"
        );
    }

    /// A full lane hands the intent straight back, so the decision stage can
    /// A full lane hands the intent straight back, so the decision stage can
    /// return the reservation instead of abandoning it in a queue nobody drains.
    #[tokio::test]
    async fn a_full_lane_hands_the_intent_back() {
        // The gate is shut, but nothing here waits on it: the determinism comes
        // from the cooperative scheduler, not from the gate. In a
        // current-thread runtime a spawned task is not polled until the test
        // future awaits something, and there is no await between the spawn and
        // the two sends below. So the worker has demonstrably not taken the
        // first intent yet, and a depth-1 lane is full after one send.
        let gate = Arc::new(Semaphore::new(0));
        let broker = Arc::new(GatedBroker {
            gate,
            seen: Arc::new(Mutex::new(Vec::new())),
        });

        let handle = ExecutionTask::new(broker, 1).spawn();

        handle
            .try_send_entry(intent(1, OrderSide::Buy, Lane::Entry))
            .expect("a depth-1 lane accepts the first intent");

        // The second does not fit, and comes back whole.
        let returned = handle
            .try_send_entry(intent(2, OrderSide::Buy, Lane::Entry))
            .expect_err("a full lane must hand the intent back");
        assert_eq!(returned.order.id, Uuid::from_u128(2));
        assert_eq!(returned.notional, 100.0, "the reservation travels with it");
        assert_eq!(returned.lane, Lane::Entry);

        // The exit lane holds one too, and is separate from the entry lane,
        // so filling the entry lane says nothing about it.
        handle
            .try_send_exit(intent(3, OrderSide::Sell, Lane::Exit))
            .expect("a depth-1 exit lane accepts its first intent");
        let exit = handle
            .try_send_exit(intent(4, OrderSide::Sell, Lane::Exit))
            .expect_err("a full exit lane must hand the intent back");
        assert_eq!(exit.order.id, Uuid::from_u128(4));
        assert_eq!(exit.lane, Lane::Exit);
        assert_eq!(exit.notional, 100.0, "the reservation travels with it");
    }

    /// Closing both lanes ends the task, and the shutdown is observable from the
    /// ack channel without a second mechanism.
    #[tokio::test]
    async fn closing_both_lanes_ends_the_task() {
        let gate = Arc::new(Semaphore::new(0));
        let broker = Arc::new(GatedBroker {
            gate,
            seen: Arc::new(Mutex::new(Vec::new())),
        });

        let (entry_tx, entry_rx) = tokio::sync::mpsc::channel::<Intent>(4);
        let (exit_tx, exit_rx) = tokio::sync::mpsc::channel::<Intent>(4);
        let (ack_tx, mut ack_rx) = tokio::sync::mpsc::channel::<Ack>(4);
        tokio::spawn(ExecutionTask::new(broker, 4).run(exit_rx, entry_rx, ack_tx));

        drop(exit_tx);
        drop(entry_tx);

        let closed = tokio::time::timeout(Duration::from_secs(1), ack_rx.recv()).await;
        assert!(closed.is_ok(), "the task must exit once both lanes close");
        assert!(
            ack_rx.recv().await.is_none(),
            "a finished task leaves the ack channel closed"
        );
    }
}
