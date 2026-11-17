//! Spec 00: one loop over the node's events, which wakes whoever waits on a payment. What
//! they read is the node's payment store, which LDK Node updates before it queues an event,
//! so a waiter that starts late or misses a wake-up still finds the payment settled; why a
//! payment failed, which only its event says, the loop keeps for the waiter to take.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use ldk_node::lightning::ln::channelmanager::PaymentId;
use ldk_node::lightning_types::payment::PaymentHash;
use ldk_node::{Event, Node, NodeError, PaymentReceiveFailureReason};
use tokio::runtime::Handle;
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
    #[error("the node's event loop ended while waiting for payment {payment_hash}")]
    LoopEnded { payment_hash: PaymentHash },
}

/// Why the loop ended.
#[derive(Clone, Copy)]
enum End {
    Ended,
    Unhandled(NodeError),
}

#[derive(Default)]
struct Shared {
    wake: Notify,
    /// Why LDK gave up on a send, which only its event says.
    failures: Mutex<HashMap<PaymentId, Reason>>,
    /// Why an inbound payment was failed back, the first reason for its hash.
    receive_failures: Mutex<HashMap<PaymentHash, PaymentReceiveFailureReason>>,
    end: Mutex<Option<End>>,
}

/// Marks the loop ended and wakes every waiter, however it ends: returned, aborted or panicked.
struct Ending(Arc<Shared>);

impl Drop for Ending {
    fn drop(&mut self) {
        lock(&self.0.end).get_or_insert(End::Ended);
        self.0.wake.notify_waiters();
    }
}

/// The loop over the node's events, running from the node's start to its stop.
pub(crate) struct Events {
    task: Option<JoinHandle<()>>,
    shared: Arc<Shared>,
}

impl Events {
    pub(crate) fn start(runtime: &Handle, node: Arc<Node>) -> Self {
        let shared = Arc::new(Shared::default());
        // Made here, so a loop dropped before its first poll still ends.
        let ending = Ending(Arc::clone(&shared));
        let task = runtime.spawn(run(node, ending));
        Self {
            task: Some(task),
            shared,
        }
    }

    /// Ends the loop; what it returns resolves once the loop has, so nothing of it runs while
    /// the node stops. `None` once ended before.
    pub(crate) fn end(&mut self) -> Option<impl Future<Output = ()> + Send + 'static> {
        let task = self.task.take()?;
        task.abort();
        Some(async move {
            let _ = task.await;
        })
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
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

async fn run(node: Arc<Node>, ending: Ending) {
    let shared = &ending.0;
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
            *lock(&shared.end) = Some(End::Unhandled(error));
            return;
        }
    }
}

impl Wallet {
    /// Waits until `check` finds `payment_hash`'s payment settled in the node's store,
    /// checking again on each event; dropping the future ends the wait.
    pub(crate) async fn wait_until<T, E: From<WaitError>>(
        &self,
        payment_hash: PaymentHash,
        mut check: impl AsyncFnMut() -> Result<Option<T>, E>,
    ) -> Result<T, E> {
        let shared = &self.events.shared;
        loop {
            // Armed before the store is read, so an event in between still wakes it.
            let notified = shared.wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(end) = *lock(&shared.end) {
                return Err(match end {
                    End::Ended => WaitError::LoopEnded { payment_hash },
                    End::Unhandled(source) => WaitError::EventHandled {
                        payment_hash,
                        source,
                    },
                }
                .into());
            }
            if let Some(done) = check().await? {
                return Ok(done);
            }
            notified.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_loop_ending_wakes_every_waiter() {
        let shared = Arc::new(Shared::default());
        let notified = shared.wake.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        drop(Ending(Arc::clone(&shared)));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(notified);
        assert!(matches!(*lock(&shared.end), Some(End::Ended)));
    }

    #[test]
    fn the_loop_ending_keeps_why_it_ended() {
        let shared = Arc::new(Shared::default());
        *lock(&shared.end) = Some(End::Unhandled(NodeError::PersistenceFailed));
        drop(Ending(Arc::clone(&shared)));
        assert!(matches!(
            *lock(&shared.end),
            Some(End::Unhandled(NodeError::PersistenceFailed))
        ));
    }
}
