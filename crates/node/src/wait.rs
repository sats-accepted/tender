//! Spec 01, The API: one loop over the node's events, translated into the wallet's and sent to
//! every subscriber. What a payment now is comes from the node's payment store, which LDK Node
//! updates before it queues an event, so a subscriber that starts late still finds a payment
//! settled; why a payment failed only its event says.

use std::sync::{Arc, OnceLock};

use ldk_node::lightning_types::payment::PaymentHash;
use ldk_node::{Event, Node, NodeError, PaymentReceiveFailureReason};
use tokio::runtime::Handle;
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::RecvError;
use tokio::task::JoinHandle;
use wallet_core::amount::Msat;

use crate::Wallet;
use crate::pay::Reason;

/// How many events a subscriber may fall behind before it is told it has.
const BACKLOG: usize = 256;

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

/// Why LDK Node or LDK refused a payment to the wallet, short of an overcharge.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Refusal {
    /// A payment of the wallet's own, back to itself.
    Circular,
    /// A payment with the same hash was already received.
    Duplicate,
    /// LDK failed it back itself, for instance on a multi-part timeout; its reason is logged.
    Other,
    /// The LSP withheld a fee from a payment whose invoice allows none.
    UnexpectedFee { withheld: Msat },
    /// A payment hash the node does not know.
    UnknownHash,
    /// A payment whose preimage the node does not know.
    UnknownPreimage,
}

/// Why a payment to the wallet was failed back.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FailedBack {
    /// Spec 00: the LSP withheld more than it quoted, checked as a counterparty's would be.
    Overcharged {
        withheld: Msat,
        quoted: Msat,
    },
    Refused(Refusal),
}

impl FailedBack {
    /// The reason's name, in `snake_case`.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Overcharged { .. } => "lsp_overcharged",
            Self::Refused(Refusal::Circular) => "circular_payment",
            Self::Refused(Refusal::Duplicate) => "duplicate_payment",
            Self::Refused(Refusal::Other) => "other",
            Self::Refused(Refusal::UnexpectedFee { .. }) => "unexpected_skimmed_fee",
            Self::Refused(Refusal::UnknownHash) => "unknown_payment_hash",
            Self::Refused(Refusal::UnknownPreimage) => "unknown_preimage",
        }
    }

    /// What the LSP withheld from the payment, where that is why it failed.
    pub fn withheld(&self) -> Option<Msat> {
        match self {
            Self::Overcharged { withheld, .. }
            | Self::Refused(Refusal::UnexpectedFee { withheld }) => Some(*withheld),
            Self::Refused(_) => None,
        }
    }

    /// What the LSP quoted, where it withheld more.
    pub fn quoted(&self) -> Option<Msat> {
        match self {
            Self::Overcharged { quoted, .. } => Some(*quoted),
            Self::Refused(_) => None,
        }
    }
}

impl From<PaymentReceiveFailureReason> for FailedBack {
    fn from(reason: PaymentReceiveFailureReason) -> Self {
        match reason {
            PaymentReceiveFailureReason::CircularPayment => Self::Refused(Refusal::Circular),
            PaymentReceiveFailureReason::DuplicatePayment => Self::Refused(Refusal::Duplicate),
            PaymentReceiveFailureReason::ExcessiveSkimmedFee {
                counterparty_skimmed_fee_msat,
                max_total_opening_fee_msat,
            } => Self::Overcharged {
                withheld: Msat(counterparty_skimmed_fee_msat),
                quoted: Msat(max_total_opening_fee_msat),
            },
            PaymentReceiveFailureReason::Other => Self::Refused(Refusal::Other),
            PaymentReceiveFailureReason::UnexpectedSkimmedFee {
                counterparty_skimmed_fee_msat,
            } => Self::Refused(Refusal::UnexpectedFee {
                withheld: Msat(counterparty_skimmed_fee_msat),
            }),
            PaymentReceiveFailureReason::UnknownPaymentHash => Self::Refused(Refusal::UnknownHash),
            PaymentReceiveFailureReason::UnknownPreimage => Self::Refused(Refusal::UnknownPreimage),
        }
    }
}

/// The wallet's event loop has ended, so no event follows.
#[derive(Debug, thiserror::Error)]
#[error("the wallet's event loop has ended")]
pub struct EventsEnded {
    /// The error it ended on, if it did not end because it was told to.
    #[source]
    pub source: Option<NodeError>,
}

/// Something that changed in the wallet; what it now is, its reads say.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WalletEvent {
    /// A payment to the wallet was failed back; the payer may try again.
    FailedBack {
        payment_hash: PaymentHash,
        reason: FailedBack,
    },
    /// A send the wallet made failed.
    PaymentFailed {
        payment_hash: PaymentHash,
        reason: Reason,
    },
    /// A payment to the wallet was claimed.
    PaymentReceived { payment_hash: PaymentHash },
    /// A send the wallet made succeeded.
    PaymentSucceeded { payment_hash: PaymentHash },
}

impl WalletEvent {
    /// The payment the event is about.
    pub fn payment_hash(&self) -> PaymentHash {
        match self {
            Self::FailedBack { payment_hash, .. }
            | Self::PaymentFailed { payment_hash, .. }
            | Self::PaymentReceived { payment_hash }
            | Self::PaymentSucceeded { payment_hash } => *payment_hash,
        }
    }
}

/// The wallet's event for LDK Node's `event`, if it has one.
fn translate(event: &Event) -> Option<WalletEvent> {
    match event {
        Event::PaymentFailed {
            payment_hash: Some(payment_hash),
            reason,
            ..
        } => Some(WalletEvent::PaymentFailed {
            payment_hash: *payment_hash,
            reason: Reason(*reason),
        }),
        Event::PaymentReceiveFailed {
            payment_hash,
            reason,
        } => Some(WalletEvent::FailedBack {
            payment_hash: *payment_hash,
            reason: (*reason).into(),
        }),
        Event::PaymentReceived { payment_hash, .. } => Some(WalletEvent::PaymentReceived {
            payment_hash: *payment_hash,
        }),
        Event::PaymentSuccessful { payment_hash, .. } => Some(WalletEvent::PaymentSucceeded {
            payment_hash: *payment_hash,
        }),
        _ => None,
    }
}

/// What a subscriber reads next.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Next {
    /// The event loop ended: no event follows.
    Ended,
    Event(WalletEvent),
    /// The subscriber fell this many events behind, which are gone; it reads the state again.
    Lagged(u64),
}

/// The wallet's events from the moment of subscribing, in the order the wallet saw them.
pub struct Subscription(broadcast::Receiver<WalletEvent>);

impl Subscription {
    /// The next event, once there is one.
    pub async fn next(&mut self) -> Next {
        match self.0.recv().await {
            Ok(event) => Next::Event(event),
            Err(RecvError::Lagged(missed)) => Next::Lagged(missed),
            Err(RecvError::Closed) => Next::Ended,
        }
    }
}

/// The loop over the node's events, running from the node's start to its stop.
pub(crate) struct Events {
    task: Option<JoinHandle<()>>,
    /// Why the loop ended, if it did not end because it was told to.
    unhandled: Arc<OnceLock<NodeError>>,
    /// Never read: it makes subscribers, and holds no sender, so they see the loop end.
    template: broadcast::Receiver<WalletEvent>,
}

impl Events {
    pub(crate) fn start(runtime: &Handle, node: Arc<Node>) -> Self {
        let unhandled = Arc::new(OnceLock::new());
        // The loop holds the only sender, so however it ends, every subscriber sees it.
        let (sender, template) = broadcast::channel(BACKLOG);
        let task = runtime.spawn(run(node, sender, Arc::clone(&unhandled)));
        Self {
            task: Some(task),
            unhandled,
            template,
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

    pub(crate) fn subscribe(&self) -> Subscription {
        Subscription(self.template.resubscribe())
    }

    /// What a wait on `payment_hash` ends with once the loop has.
    fn ended(&self, payment_hash: PaymentHash) -> WaitError {
        ended(payment_hash, self.unhandled.get().copied())
    }
}

/// What a wait on `payment_hash` ends with once the loop has, given the error it ended on.
fn ended(payment_hash: PaymentHash, unhandled: Option<NodeError>) -> WaitError {
    match unhandled {
        None => WaitError::LoopEnded { payment_hash },
        Some(source) => WaitError::EventHandled {
            payment_hash,
            source,
        },
    }
}

async fn run(
    node: Arc<Node>,
    sender: broadcast::Sender<WalletEvent>,
    unhandled: Arc<OnceLock<NodeError>>,
) {
    loop {
        let event = node.next_event_async().await;
        if let Some(event) = translate(&event) {
            // None subscribed is no failure: what changed is in the store.
            let _ = sender.send(event);
        }
        // An event not yet marked handled replays on the next start, which subscribers
        // reading the store take in their stride.
        if let Err(error) = node.event_handled() {
            // Set before the sender drops, so every subscriber that sees the end finds why.
            let _ = unhandled.set(error);
            return;
        }
    }
}

impl Wallet {
    /// The wallet's events from now on, to every subscriber, until its node stops.
    pub fn subscribe(&self) -> Subscription {
        self.events.subscribe()
    }

    /// Why the wallet's event loop ended, once it has; a subscription made then ends at once.
    pub fn events_ended(&self) -> Option<EventsEnded> {
        self.events.template.is_closed().then(|| EventsEnded {
            source: self.events.unhandled.get().copied(),
        })
    }

    /// Waits until `check` finds `payment_hash`'s payment settled, checking first and again
    /// on each of `events`, which it is given; dropping the future ends the wait. Subscribed
    /// before what is waited on began, `events` misses nothing of it.
    pub(crate) async fn wait_until<T, E: From<WaitError>>(
        &self,
        payment_hash: PaymentHash,
        mut events: Subscription,
        mut check: impl AsyncFnMut(Option<Next>) -> Result<Option<T>, E>,
    ) -> Result<T, E> {
        let mut next = None;
        loop {
            if let Some(done) = check(next).await? {
                return Ok(done);
            }
            next = match events.next().await {
                Next::Ended => return Err(self.events.ended(payment_hash).into()),
                next => Some(next),
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use ldk_node::lightning::events::PaymentFailureReason;
    use ldk_node::lightning::ln::channelmanager::PaymentId;

    use super::*;

    const HASH: PaymentHash = PaymentHash([1; 32]);

    #[test]
    fn a_send_that_failed_is_an_event_with_ldks_reason() {
        let event = Event::PaymentFailed {
            payment_id: PaymentId([1; 32]),
            payment_hash: Some(HASH),
            reason: Some(PaymentFailureReason::RouteNotFound),
        };
        assert_eq!(
            translate(&event),
            Some(WalletEvent::PaymentFailed {
                payment_hash: HASH,
                reason: Reason(Some(PaymentFailureReason::RouteNotFound)),
            })
        );
    }

    #[test]
    fn an_lsp_withholding_more_than_it_quoted_is_an_overcharge() {
        let event = Event::PaymentReceiveFailed {
            payment_hash: HASH,
            reason: PaymentReceiveFailureReason::ExcessiveSkimmedFee {
                counterparty_skimmed_fee_msat: 2_000_000,
                max_total_opening_fee_msat: 1_000_000,
            },
        };
        assert_eq!(
            translate(&event),
            Some(WalletEvent::FailedBack {
                payment_hash: HASH,
                reason: FailedBack::Overcharged {
                    withheld: Msat(2_000_000),
                    quoted: Msat(1_000_000),
                },
            })
        );
    }

    #[test]
    fn a_payment_to_the_wallet_failed_back_names_why() {
        let event = Event::PaymentReceiveFailed {
            payment_hash: HASH,
            reason: PaymentReceiveFailureReason::Other,
        };
        assert_eq!(
            translate(&event),
            Some(WalletEvent::FailedBack {
                payment_hash: HASH,
                reason: FailedBack::Refused(Refusal::Other),
            })
        );
    }

    #[test]
    fn a_send_failed_with_no_hash_is_no_wallet_event() {
        let event = Event::PaymentFailed {
            payment_id: PaymentId([1; 32]),
            payment_hash: None,
            reason: None,
        };
        assert_eq!(translate(&event), None);
    }

    #[test]
    fn every_subscriber_sees_the_loop_end() {
        let (sender, template) = broadcast::channel::<WalletEvent>(BACKLOG);
        let mut subscription = Subscription(template.resubscribe());
        sender
            .send(WalletEvent::PaymentReceived { payment_hash: HASH })
            .unwrap();
        drop(sender);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            assert_eq!(
                subscription.next().await,
                Next::Event(WalletEvent::PaymentReceived { payment_hash: HASH })
            );
            assert_eq!(subscription.next().await, Next::Ended);
        });
    }

    #[test]
    fn a_loop_that_could_not_mark_an_event_handled_says_so_to_a_waiter() {
        assert!(matches!(
            ended(HASH, Some(NodeError::PersistenceFailed)),
            WaitError::EventHandled {
                source: NodeError::PersistenceFailed,
                ..
            }
        ));
        assert!(matches!(ended(HASH, None), WaitError::LoopEnded { .. }));
    }

    #[test]
    fn a_reason_is_named_in_snake_case() {
        assert_eq!(
            FailedBack::from(PaymentReceiveFailureReason::UnknownPaymentHash).code(),
            "unknown_payment_hash"
        );
        let overcharged = FailedBack::Overcharged {
            withheld: Msat(2),
            quoted: Msat(1),
        };
        assert_eq!(overcharged.code(), "lsp_overcharged");
        assert_eq!(overcharged.withheld(), Some(Msat(2)));
        assert_eq!(overcharged.quoted(), Some(Msat(1)));
        let unexpected = FailedBack::from(PaymentReceiveFailureReason::UnexpectedSkimmedFee {
            counterparty_skimmed_fee_msat: 3,
        });
        assert_eq!(unexpected.code(), "unexpected_skimmed_fee");
        assert_eq!(unexpected.withheld(), Some(Msat(3)));
        assert_eq!(unexpected.quoted(), None);
        assert_eq!(
            Reason(Some(PaymentFailureReason::RouteNotFound)).code(),
            "route_not_found"
        );
        assert_eq!(Reason(None).code(), "unknown");
    }

    #[test]
    fn a_subscriber_too_slow_is_told_how_far_it_fell_behind() {
        let (sender, template) = broadcast::channel::<WalletEvent>(1);
        let mut subscription = Subscription(template.resubscribe());
        for _ in 0..3 {
            let _ = sender.send(WalletEvent::PaymentReceived { payment_hash: HASH });
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        assert_eq!(runtime.block_on(subscription.next()), Next::Lagged(2));
    }
}
