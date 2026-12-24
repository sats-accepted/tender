//! Spec 03, Receives and the splice slot: a buy of inbound capacity, the start of a splice-in and
//! that of a send on chain exclude each other.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use tokio::sync::{OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock};

/// The channel's one splice slot, as the wallet's own tasks contend for it.
#[derive(Clone, Debug, Default)]
pub(crate) struct SpliceSlot(Arc<RwLock<()>>);

/// Held from a receive's check of the slot until its bought invoice is recorded.
#[derive(Debug)]
pub(crate) struct Buying {
    _held: OwnedRwLockReadGuard<()>,
}

/// Held while a splice of the wallet's, in or out, is decided on and handed to LDK.
#[derive(Debug)]
pub(crate) struct Starting {
    _held: OwnedRwLockWriteGuard<()>,
}

impl SpliceSlot {
    /// Waits for a start under way or queued, never for other buys alone.
    pub(crate) async fn buy(&self) -> Buying {
        Buying {
            _held: Arc::clone(&self.0).read_owned().await,
        }
    }

    /// Waits for the buys and the start under way or queued. The event loop must not: it takes the
    /// slot by [`Starts`].
    pub(crate) async fn start(&self) -> Starting {
        Starting {
            _held: Arc::clone(&self.0).write_owned().await,
        }
    }
}

/// The driver's side of the slot, with at most one start queued.
pub(crate) struct Starts {
    slot: SpliceSlot,
    queued: Option<Pin<Box<dyn Future<Output = Starting> + Send>>>,
}

impl Starts {
    pub(crate) fn new(slot: SpliceSlot) -> Self {
        Self { slot, queued: None }
    }

    /// The slot, or `None` while a buy or a send's start is under way, which leaves a start for
    /// [`Self::queued`].
    pub(crate) fn try_start(&mut self) -> Option<Starting> {
        let lock = Arc::clone(&self.slot.0);
        if let Ok(held) = Arc::clone(&lock).try_write_owned() {
            return Some(Starting { _held: held });
        }
        self.queued.get_or_insert_with(|| {
            Box::pin(async move {
                Starting {
                    _held: lock.write_owned().await,
                }
            })
        });
        None
    }

    /// Resolves once the start that [`Self::try_start`] left has the slot, and never while there is
    /// none. Its place before later buys dates from the first poll: dropping this future keeps the
    /// place, and dropping `self` gives it up.
    pub(crate) async fn queued(&mut self) -> Starting {
        let Some(queued) = self.queued.as_mut() else {
            return std::future::pending().await;
        };
        let starting = queued.await;
        self.queued = None;
        starting
    }
}

#[cfg(test)]
mod tests {
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    use super::*;

    fn poll<F: Future>(future: Pin<&mut F>) -> Poll<F::Output> {
        future.poll(&mut Context::from_waker(Waker::noop()))
    }

    fn ready<F: Future>(future: F) -> F::Output {
        match poll(pin!(future)) {
            Poll::Pending => panic!("still waiting"),
            Poll::Ready(output) => output,
        }
    }

    fn waits<F: Future>(future: F) -> bool {
        poll(pin!(future)).is_pending()
    }

    #[test]
    fn a_start_while_a_receive_is_buying_queues_and_runs_once_it_ends() {
        let slot = SpliceSlot::default();
        let mut starts = Starts::new(slot.clone());
        let (first, second) = (ready(slot.buy()), ready(slot.buy()));

        assert!(starts.try_start().is_none());
        assert!(waits(starts.queued()));
        drop(first);
        assert!(waits(starts.queued()));
        drop(second);
        let starting = ready(starts.queued());

        assert!(waits(slot.buy()));
        drop(starting);
        assert!(waits(starts.queued()), "the start is queued once only");
        ready(slot.buy());
    }

    #[test]
    fn a_queued_start_goes_before_a_later_buy_though_its_wait_is_dropped_between() {
        let slot = SpliceSlot::default();
        let mut starts = Starts::new(slot.clone());
        let buying = ready(slot.buy());
        assert!(starts.try_start().is_none());
        assert!(waits(starts.queued()));

        let mut later = pin!(slot.buy());
        assert!(poll(later.as_mut()).is_pending());
        assert!(starts.try_start().is_none());
        drop(buying);
        assert!(poll(later.as_mut()).is_pending());
        drop(ready(starts.queued()));
        assert!(poll(later.as_mut()).is_ready());
    }

    #[test]
    fn a_driver_dropped_with_a_start_queued_lets_buys_through() {
        let slot = SpliceSlot::default();
        for granted in [false, true] {
            let mut starts = Starts::new(slot.clone());
            let buying = ready(slot.buy());
            assert!(starts.try_start().is_none());
            assert!(waits(starts.queued()));
            let mut later = pin!(slot.buy());
            assert!(poll(later.as_mut()).is_pending());
            let kept = if granted {
                // The slot is the queued start's from here, though nothing has polled it.
                drop(buying);
                None
            } else {
                Some(buying)
            };
            assert!(poll(later.as_mut()).is_pending());

            drop(starts);
            assert!(poll(later.as_mut()).is_ready(), "granted: {granted}");
            drop(kept);
        }
    }
}
