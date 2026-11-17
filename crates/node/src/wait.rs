//! Spec 00: one loop over the node's events, which wakes whoever waits on a payment. What
//! they read is the node's payment store, which LDK Node updates before it queues an event,
//! so a waiter that starts late or misses a wake-up still finds the payment settled; why a
//! payment failed, which only its event says, the loop keeps for the waiter to take.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use ldk_node::lightning::ln::channelmanager::PaymentId;
use ldk_node::lightning_types::payment::PaymentHash;
use ldk_node::{Event, Node, NodeError, PaymentReceiveFailureReason};
use tokio::runtime::Runtime;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::Wallet;
use crate::pay::Reason;

#[derive(Debug, thiserror::Error)]
pub enum WaitError {
    #[error("handling the node's events while waiting for payment {payment_hash}")]
    EventHandled {
        payment_hash: PaymentHash,
        #[source]
        source: NodeError,
    },
    #[error("stopped waiting for payment {payment_hash} on an interrupt; it may still settle")]
    Interrupted { payment_hash: PaymentHash },
    #[error("the node's event loop ended while waiting for payment {payment_hash}")]
    LoopEnded { payment_hash: PaymentHash },
}

#[derive(Default)]
struct Shared {
    wake: Notify,
    /// Why LDK gave up on a send, which only its event says.
    failures: Mutex<HashMap<PaymentId, Reason>>,
    /// Why an inbound payment was failed back, the first reason for its hash.
    receive_failures: Mutex<HashMap<PaymentHash, PaymentReceiveFailureReason>>,
    /// The loop's end, when the node could not mark an event handled.
    broken: Mutex<Option<NodeError>>,
}

/// The loop over the node's events, running from the node's start to its stop.
pub(crate) struct Events {
    task: Option<JoinHandle<()>>,
    shared: Arc<Shared>,
}

impl Events {
    pub(crate) fn start(runtime: &Runtime, node: Arc<Node>) -> Self {
        let shared = Arc::new(Shared::default());
        let task = runtime.spawn(run(node, Arc::clone(&shared)));
        Self {
            task: Some(task),
            shared,
        }
    }

    /// Ends the loop and waits until it has, so nothing of it runs while the node stops.
    pub(crate) fn stop(&mut self, runtime: &Runtime) {
        if let Some(task) = self.task.take() {
            task.abort();
            let _ = runtime.block_on(task);
        }
    }

    /// Forgets any failure recorded for `payment_id`, before a new attempt at it.
    pub(crate) fn forget(&self, payment_id: &PaymentId) {
        lock(&self.shared.failures).remove(payment_id);
    }

    /// Takes why a payment for `payment_hash` was failed back, once its event has arrived.
    pub(crate) fn take_receive_failure(
        &self,
        payment_hash: &PaymentHash,
    ) -> Option<PaymentReceiveFailureReason> {
        lock(&self.shared.receive_failures).remove(payment_hash)
    }

    /// Takes the failure recorded for `payment_id`, once its event has arrived.
    pub(crate) fn take_failure(&self, payment_id: &PaymentId) -> Option<Reason> {
        lock(&self.shared.failures).remove(payment_id)
    }

    fn ended(&self) -> bool {
        self.task.as_ref().is_none_or(JoinHandle::is_finished)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

async fn run(node: Arc<Node>, shared: Arc<Shared>) {
    loop {
        let event = node.next_event_async().await;
        match event {
            Event::PaymentFailed {
                payment_id, reason, ..
            } => {
                lock(&shared.failures).insert(payment_id, Reason(reason));
            }
            Event::PaymentReceiveFailed {
                payment_hash,
                reason,
            } => {
                lock(&shared.receive_failures)
                    .entry(payment_hash)
                    .or_insert(reason);
            }
            _ => {}
        }
        shared.wake.notify_waiters();
        // An event not yet marked handled replays on the next start, which waiters reading
        // the store take in their stride.
        if let Err(error) = node.event_handled() {
            *lock(&shared.broken) = Some(error);
            shared.wake.notify_waiters();
            return;
        }
    }
}

impl Wallet {
    /// Blocks until `check` finds `payment_hash`'s payment settled in the node's store,
    /// checking again on each event, or until an interrupt.
    pub(crate) fn wait_until<T, E: From<WaitError>>(
        &self,
        payment_hash: PaymentHash,
        mut check: impl FnMut() -> Result<Option<T>, E>,
    ) -> Result<T, E> {
        let shared = &self.events.shared;
        let settled = async {
            loop {
                // Armed before the store is read, so an event in between still wakes it.
                let notified = shared.wake.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if let Some(source) = *lock(&shared.broken) {
                    return Err(WaitError::EventHandled {
                        payment_hash,
                        source,
                    }
                    .into());
                }
                if self.events.ended() {
                    return Err(WaitError::LoopEnded { payment_hash }.into());
                }
                if let Some(done) = check()? {
                    return Ok(done);
                }
                notified.await;
            }
        };
        self.runtime.block_on(async {
            tokio::select! {
                settled = settled => settled,
                // Without a handler an interrupt kills the process, so a failed one only waits on.
                () = async {
                    if tokio::signal::ctrl_c().await.is_err() {
                        std::future::pending::<()>().await;
                    }
                } => Err(WaitError::Interrupted { payment_hash }.into()),
            }
        })
    }
}
