//! Spec 01, The API: one loop over the node's events, translated into the wallet's and sent to
//! every subscriber. What a payment now is comes from the node's payment store, which LDK Node
//! updates before it queues an event, so a subscriber that starts late still finds a payment
//! settled; why a payment to an invoice of the wallet's was failed back, or why a send of its
//! own failed, it records before it sends.

use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, SystemTimeError, UNIX_EPOCH};

use tender_core::activity::{ClosingType, MaxActivityEntries, PendingCandidate, UserSpliceId};
use tender_core::amount::{Msat, NotMsat};
use tender_core::error::ErrorKind;
use tender_core::invoice::Deadlines;
use tender_core::splice_in::HeldPart;
use tender_ldk_engine::bitcoin::Txid;
use tender_ldk_engine::lightning::ln::channelmanager::PaymentId;
use tender_ldk_engine::lightning::ln::types::ChannelId;
use tender_ldk_engine::lightning_types::payment::PaymentHash;
use tender_ldk_engine::payment::{
    ConfirmationStatus, FailureProvenance, PaymentDirection, UnspentOutput,
};
use tender_ldk_engine::{
    ChannelDetails, Event, Node, NodeError, OnchainSyncedTx, PaymentReceiveFailureReason,
};
use tokio::runtime::Handle;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{broadcast, mpsc, watch};
use tokio::task::{JoinError, JoinHandle};

use crate::Wallet;
use crate::activity::{self, ActivityHookError, ActivitySource};
use crate::activity_store::{ActivityStore, ActivityStoreError, IndexScanTask};
use crate::balance;
use crate::hand_off::HandOffs;
use crate::invoices::{
    self, BatchLookupError, Change, ExpireBatchError, ExpiryOutcome, RecordError, RepairError,
};
use crate::kv::{self, KvError, KvStore};
use crate::onchain_sends::{
    self, OnchainSendEvent, OnchainSendFailure, OnchainSendId, SendQuery, SendView, SettleError,
};
use crate::pay::Reason;
use crate::slot::SpliceSlot;
use crate::splice_in::{
    self, Driver, SpliceInConfig, SpliceInError, SpliceInEvent, SpliceInFailure, SpliceInStoreError,
};

/// How many events a subscriber may fall behind before it is told it has.
const BACKLOG: usize = 256;
/// How many new invoice deadlines may queue before a receive waits for the loop to drain them.
const DEADLINE_CAPACITY: usize = 256;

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
    /// The payer sent a required TLV the node does not know; LDK Node logs its type.
    UnknownRequiredTlv,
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
            Self::Refused(Refusal::UnknownRequiredTlv) => "unknown_required_tlv",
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

/// Its record form: the code, then what the LSP withheld and quoted where they are why, in
/// millisatoshis, as `lsp_overcharged 2000000 1000000`.
impl fmt::Display for FailedBack {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())?;
        [self.withheld(), self.quoted()]
            .into_iter()
            .flatten()
            .try_for_each(|amount| write!(f, " {}", amount.0))
    }
}

/// Text that is not a [`FailedBack`] in its record form.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum NotFailedBack {
    #[error("{text:?} names an amount that is not one")]
    Amount {
        text: String,
        #[source]
        source: NotMsat,
    },
    #[error("{0:?} is not a reason a payment was failed back")]
    Form(String),
}

impl FromStr for FailedBack {
    type Err = NotFailedBack;

    fn from_str(text: &str) -> Result<Self, NotFailedBack> {
        let refused = || NotFailedBack::Form(text.to_string());
        let words: Vec<&str> = text.split(' ').collect();
        let amount = |word: &str| {
            word.parse::<Msat>()
                .map_err(|source| NotFailedBack::Amount {
                    text: text.to_string(),
                    source,
                })
        };
        match words.as_slice() {
            ["circular_payment"] => Ok(Self::Refused(Refusal::Circular)),
            ["duplicate_payment"] => Ok(Self::Refused(Refusal::Duplicate)),
            ["lsp_overcharged", withheld, quoted] => Ok(Self::Overcharged {
                withheld: amount(withheld)?,
                quoted: amount(quoted)?,
            }),
            ["other"] => Ok(Self::Refused(Refusal::Other)),
            ["unexpected_skimmed_fee", withheld] => Ok(Self::Refused(Refusal::UnexpectedFee {
                withheld: amount(withheld)?,
            })),
            ["unknown_payment_hash"] => Ok(Self::Refused(Refusal::UnknownHash)),
            ["unknown_preimage"] => Ok(Self::Refused(Refusal::UnknownPreimage)),
            ["unknown_required_tlv"] => Ok(Self::Refused(Refusal::UnknownRequiredTlv)),
            _ => Err(refused()),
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
            PaymentReceiveFailureReason::UnknownRequiredTlv { .. } => {
                Self::Refused(Refusal::UnknownRequiredTlv)
            }
        }
    }
}

/// The wallet's event loop has ended, so no event follows.
#[derive(Debug, thiserror::Error)]
#[error("the wallet's event loop has ended")]
pub struct EventsEnded {
    /// The error it ended on, if it did not end because it was told to.
    #[source]
    source: Option<Arc<Unhandled>>,
}

#[cfg(test)]
impl EventsEnded {
    /// A loop told to stop.
    pub(crate) const STOPPED: Self = Self { source: None };
}

impl EventsEnded {
    pub fn kind(&self) -> ErrorKind {
        ErrorKind::Transient
    }
}

fn format_invoices(hashes: &[PaymentHash]) -> String {
    match hashes {
        [only] => format!("invoice {only}"),
        many => format!(
            "invoices {}",
            many.iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// What failed the wallet's event loop, leaving the event it was on unhandled so that it
/// replays on the next start.
#[derive(Debug, thiserror::Error)]
pub enum Unhandled {
    #[error("recording activity entry for a node event")]
    Activity(#[source] ActivityStoreError),
    #[error("reading node state for an activity entry")]
    ActivityNode(#[source] NodeError),
    #[error("reading node state for an activity entry: task did not finish")]
    ActivityUnfinished(#[source] JoinError),
    #[error("reading the clock to tell which invoices have expired: it is before the Unix epoch")]
    Clock(#[source] SystemTimeError),
    #[error("marking an event of the node's handled")]
    EventHandled(#[source] NodeError),
    #[error("telling whether {} expired", format_invoices(payment_hashes))]
    Expiry {
        payment_hashes: Vec<PaymentHash>,
        #[source]
        source: RecordError,
    },
    #[error(
        "telling whether {} expired: its task did not finish",
        format_invoices(payment_hashes)
    )]
    ExpiryUnfinished {
        payment_hashes: Vec<PaymentHash>,
        #[source]
        source: JoinError,
    },
    #[error("reading on-chain outputs to detect deposits: the task did not finish")]
    ListUnspent(#[source] JoinError),
    #[error("handling the node's events: the loop's task was dropped before it ended")]
    LoopDropped,
    #[error("handling the node's events: the loop's task did not finish")]
    LoopUnfinished(#[source] JoinError),
    #[error("applying a splice event to the sends on chain")]
    OnchainSend(#[source] SettleError),
    #[error("recording what changed for payment {payment_hash}")]
    Record {
        payment_hash: PaymentHash,
        #[source]
        source: RecordError,
    },
    #[error("driving automatic splice-ins")]
    SpliceIn(#[source] SpliceInError),
}

/// Confirmation state of a newly seen or newly confirmed on-chain deposit.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum DepositConfirmation {
    Confirmed,
    Unconfirmed,
}

/// Something that changed in the wallet; what it now is, its reads say.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WalletEvent {
    /// A channel closed; `closing_type` matches the activity row's resolved type.
    ChannelClosed {
        channel_id: ChannelId,
        closing_type: ClosingType,
    },
    /// A payment to the wallet was failed back; the payer may try again.
    FailedBack {
        payment_hash: PaymentHash,
        reason: FailedBack,
    },
    /// An invoice the wallet made reached its end unpaid, by the wallet's clock.
    InvoiceExpired { payment_hash: PaymentHash },
    /// A fee bump of an on-chain send failed before signing, or its round died.
    OnchainPaymentBumpFailed {
        id: OnchainSendId,
        bump_id: UserSpliceId,
        reason: OnchainSendFailure,
    },
    /// An on-chain send confirmed on chain.
    OnchainPaymentConfirmed { id: OnchainSendId, txid: Txid },
    /// An on-chain send or replacement transaction was signed and is confirming, or returned to
    /// confirming after a reorg.
    OnchainPaymentConfirming { id: OnchainSendId, txid: Txid },
    /// An on-chain send conflicted with a confirmed transaction.
    OnchainPaymentConflicted { id: OnchainSendId, txid: Txid },
    /// An on-chain send was recorded as failed.
    OnchainPaymentFailed {
        id: OnchainSendId,
        reason: OnchainSendFailure,
    },
    /// An on-chain deposit was first seen or confirmed.
    OnchainReceived {
        txid: Txid,
        status: DepositConfirmation,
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
    /// A splice-in locked on the channel and its coins are spendable.
    SpliceInConfirmed { txid: Txid },
    /// A splice-in failed and its coins are free for a later trigger.
    SpliceInFailed { reason: SpliceInFailure },
    /// Coins began a hold over the fee-rate limit or the splice-in fee share. `held` is their
    /// pending part when the hold began, not a live value: `Wallet::balance` holds the current one.
    SpliceInHeld { held: HeldPart },
    /// A splice-in was negotiated and signed.
    SpliceInStarted { txid: Txid },
}

impl From<OnchainSendEvent> for WalletEvent {
    fn from(event: OnchainSendEvent) -> Self {
        match event {
            OnchainSendEvent::BumpFailed {
                id,
                bump_id,
                reason,
            } => Self::OnchainPaymentBumpFailed {
                id,
                bump_id,
                reason,
            },
            OnchainSendEvent::Confirmed { id, txid } => Self::OnchainPaymentConfirmed { id, txid },
            OnchainSendEvent::Confirming { id, txid } => {
                Self::OnchainPaymentConfirming { id, txid }
            }
            OnchainSendEvent::Conflicted { id, txid } => {
                Self::OnchainPaymentConflicted { id, txid }
            }
            OnchainSendEvent::Failed { id, reason } => Self::OnchainPaymentFailed { id, reason },
        }
    }
}

impl From<SpliceInEvent> for WalletEvent {
    fn from(event: SpliceInEvent) -> Self {
        match event {
            SpliceInEvent::Confirmed { txid } => Self::SpliceInConfirmed { txid },
            SpliceInEvent::Failed { reason } => Self::SpliceInFailed { reason },
            SpliceInEvent::Held { part } => Self::SpliceInHeld { held: part },
            SpliceInEvent::Started { txid } => Self::SpliceInStarted { txid },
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
            reason: Reason::from_ldk(*reason),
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

#[cfg(test)]
impl Subscription {
    /// A subscription to `events`, for a test to send on.
    pub(crate) fn to(events: broadcast::Receiver<WalletEvent>) -> Self {
        Self(events)
    }
}

/// A reserved slot for one new invoice's deadline, so sending inside a blocking call never
/// blocks or fails.
pub(crate) struct DeadlinePermit(mpsc::OwnedPermit<(PaymentHash, Duration)>);

impl DeadlinePermit {
    pub(crate) fn send(self, payment_hash: PaymentHash, ends: Duration) {
        self.0.send((payment_hash, ends));
    }
}

#[derive(Debug)]
enum End {
    Failed(Arc<Unhandled>),
    /// It was told to.
    Stopped,
}

struct Running {
    task: JoinHandle<()>,
    stop: watch::Sender<bool>,
}

/// The loop over the node's events, running from the node's start to its stop.
pub(crate) struct Events {
    /// `None` once told to stop.
    running: Option<Running>,
    /// Tells the loop of each new invoice's deadline.
    deadlines: mpsc::Sender<(PaymentHash, Duration)>,
    /// Set before the loop's last sender drops; unset after then only if its task was dropped.
    end: Arc<OnceLock<End>>,
    /// Never received on: it makes subscribers and holds no sender, so it closes with the loop.
    template: broadcast::Receiver<WalletEvent>,
}

/// Startup repair outputs handed to the event loop when the node starts.
pub(crate) struct StartupState {
    pub(crate) activity: ActivityStore,
    pub(crate) deadlines: Vec<(PaymentHash, Duration)>,
    pub(crate) hand_offs: HandOffs,
    pub(crate) index_scan: IndexScanTask,
    pub(crate) max_activity_entries: MaxActivityEntries,
    pub(crate) queued_onchain_send_events: mpsc::UnboundedReceiver<OnchainSendEvent>,
    pub(crate) seen_deposits: HashMap<Txid, DepositConfirmation>,
    pub(crate) splice_events: Vec<SpliceInEvent>,
    pub(crate) wallet_started_at_secs: u64,
}

impl Events {
    pub(crate) fn start(
        runtime: &Handle,
        node: Arc<Node>,
        kv: KvStore,
        startup: StartupState,
        splice_in_config: SpliceInConfig,
        splice_slot: SpliceSlot,
    ) -> Self {
        let end = Arc::new(OnceLock::new());
        // The loop holds the only senders, so however it ends, every subscriber sees it.
        let (sender, template) = broadcast::channel(BACKLOG);
        let (stop, mut stopping) = watch::channel(false);
        let (deadlines, mut new_deadlines) = mpsc::channel(DEADLINE_CAPACITY);
        let handling = sender.clone();
        let work = runtime.spawn(async move {
            handle(
                &node,
                &kv,
                startup,
                Driver::new(splice_in_config, splice_slot),
                &handling,
                &mut stopping,
                &mut new_deadlines,
            )
            .await
        });
        let task = runtime.spawn(run(work, sender, Arc::clone(&end)));
        Self {
            running: Some(Running { task, stop }),
            deadlines,
            end,
            template,
        }
    }

    /// Ends the loop; what it returns resolves once the loop has, so nothing of it runs while
    /// the node stops. `None` once ended before.
    pub(crate) fn end(&mut self) -> Option<impl Future<Output = ()> + Send + 'static> {
        let Running { task, stop } = self.running.take()?;
        let _ = stop.send(true);
        Some(async move {
            let _ = task.await;
        })
    }

    pub(crate) fn subscribe(&self) -> Subscription {
        Subscription(self.template.resubscribe())
    }

    /// Why the loop ended, once every subscriber can see it has.
    pub(crate) fn ended(&self) -> Option<EventsEnded> {
        self.template.is_closed().then(|| EventsEnded {
            source: self.unhandled(),
        })
    }

    /// The error the loop ended on, `None` if it was told to stop; read once it has ended, as a
    /// loop with no end recorded is taken to have been dropped.
    pub(crate) fn unhandled(&self) -> Option<Arc<Unhandled>> {
        match self.end.get() {
            None => Some(Arc::new(Unhandled::LoopDropped)),
            Some(End::Failed(unhandled)) => Some(Arc::clone(unhandled)),
            Some(End::Stopped) => None,
        }
    }

    /// Reserves a slot for one new invoice's deadline; waits while the channel is full, or
    /// returns `None` once the loop has ended.
    pub(crate) async fn reserve_deadline(&self) -> Option<DeadlinePermit> {
        reserve(&self.deadlines).await
    }
}

async fn reserve(sender: &mpsc::Sender<(PaymentHash, Duration)>) -> Option<DeadlinePermit> {
    sender
        .clone()
        .reserve_owned()
        .await
        .ok()
        .map(DeadlinePermit)
}

/// The send whose failure `event` reports.
fn failed_send(event: WalletEvent) -> Option<PaymentHash> {
    match event {
        WalletEvent::PaymentFailed { payment_hash, .. } => Some(payment_hash),
        _ => None,
    }
}

/// How the node recorded the failure of the send to `payment_hash`; `None` unless it is failed.
fn send_failure(
    node: &Node,
    payment_hash: PaymentHash,
) -> Result<Option<FailureProvenance>, NodeError> {
    node.payment_record(&PaymentId(payment_hash.0))
        .map(|record| record.and_then(|record| record.failure))
}

/// Writes what `event` changes in the wallet's records; `failure` is how the node recorded the
/// failure a `PaymentFailed` reports.
async fn apply_record(
    kv: &KvStore,
    event: WalletEvent,
    failure: Option<FailureProvenance>,
) -> Result<(), KvError> {
    let (payment_hash, change) = match event {
        WalletEvent::ChannelClosed { .. }
        | WalletEvent::InvoiceExpired { .. }
        | WalletEvent::OnchainPaymentBumpFailed { .. }
        | WalletEvent::OnchainPaymentConfirmed { .. }
        | WalletEvent::OnchainPaymentConfirming { .. }
        | WalletEvent::OnchainPaymentConflicted { .. }
        | WalletEvent::OnchainPaymentFailed { .. }
        | WalletEvent::OnchainReceived { .. }
        | WalletEvent::PaymentSucceeded { .. }
        | WalletEvent::SpliceInConfirmed { .. }
        | WalletEvent::SpliceInFailed { .. }
        | WalletEvent::SpliceInHeld { .. }
        | WalletEvent::SpliceInStarted { .. } => return Ok(()),
        WalletEvent::FailedBack {
            payment_hash,
            reason,
        } => (payment_hash, Change::FailedBack(reason)),
        WalletEvent::PaymentFailed {
            payment_hash,
            reason,
        } => {
            // Only older code's record lacks the node's reason; for any other the event is stale.
            if failure != Some(FailureProvenance::Legacy) {
                return Ok(());
            }
            return match kv.set_send_failure(payment_hash, reason).await {
                Ok(()) => Ok(()),
                Err(KvError::CorruptRecord {
                    secondary,
                    key,
                    source,
                }) => {
                    log::warn!(
                        "passing over undecodable record {}/{secondary}/{key}: {source}",
                        kv::PRIMARY
                    );
                    Ok(())
                }
                Err(error) => Err(error),
            };
        }
        WalletEvent::PaymentReceived { payment_hash } => (payment_hash, Change::Received),
    };
    invoices::change(kv, payment_hash, change).await
}

/// Writes what `event` changes in the wallet's own records.
async fn record(node: &Arc<Node>, kv: &KvStore, event: WalletEvent) -> Result<(), Unhandled> {
    let payment_hash = match event {
        WalletEvent::ChannelClosed { .. }
        | WalletEvent::InvoiceExpired { .. }
        | WalletEvent::OnchainPaymentBumpFailed { .. }
        | WalletEvent::OnchainPaymentConfirmed { .. }
        | WalletEvent::OnchainPaymentConfirming { .. }
        | WalletEvent::OnchainPaymentConflicted { .. }
        | WalletEvent::OnchainPaymentFailed { .. }
        | WalletEvent::OnchainReceived { .. }
        | WalletEvent::PaymentSucceeded { .. }
        | WalletEvent::SpliceInConfirmed { .. }
        | WalletEvent::SpliceInFailed { .. }
        | WalletEvent::SpliceInHeld { .. }
        | WalletEvent::SpliceInStarted { .. } => {
            return Ok(());
        }
        WalletEvent::FailedBack { payment_hash, .. }
        | WalletEvent::PaymentFailed { payment_hash, .. }
        | WalletEvent::PaymentReceived { payment_hash } => payment_hash,
    };
    let failed = |source| Unhandled::Record {
        payment_hash,
        source,
    };
    let failure = match failed_send(event) {
        Some(payment_hash) => {
            let node = Arc::clone(node);
            Handle::current()
                .spawn_blocking(move || send_failure(&node, payment_hash))
                .await
                .map_err(|source| failed(RecordError::SendUnfinished(source)))?
                .map_err(|source| failed(RecordError::Send(source)))?
        }
        None => None,
    };
    apply_record(kv, event, failure)
        .await
        .map_err(|source| failed(RecordError::Kv(source)))
}

#[expect(
    clippy::too_many_arguments,
    reason = "replay hooks inject store, activity store, channels, runtime, event source, ack, failure lookup, and send oracle"
)]
fn replay_queued_events_with(
    kv: &KvStore,
    activity: &ActivityStore,
    channels: &[ChannelDetails],
    runtime: &Handle,
    source: &impl ActivitySource,
    next_event: impl Fn() -> Option<Event>,
    event_handled: impl Fn() -> Result<(), NodeError>,
    failure: impl Fn(PaymentHash) -> Result<Option<FailureProvenance>, NodeError>,
    ask: impl Fn(OnchainSendId, SendQuery) -> Result<SendView, SettleError>,
) -> Result<(), RepairError> {
    while let Some(event) = next_event() {
        if let Some(wallet_event) = translate(&event) {
            let failure = failed_send(wallet_event)
                .map(|payment_hash| {
                    failure(payment_hash).map_err(|source| RepairError::Send {
                        payment_hash,
                        source,
                    })
                })
                .transpose()?
                .flatten();
            runtime
                .block_on(apply_record(kv, wallet_event, failure))
                .map_err(RepairError::Kv)?;
        }
        runtime
            .block_on(activity::handle_node_event_with(
                kv,
                activity,
                source,
                &event,
                activity::unix_now_secs(),
            ))
            .map_err(|err| match err {
                ActivityHookError::Node(source) => RepairError::ActivityNode(source),
                ActivityHookError::Shutdown(_) => {
                    unreachable!("sync startup replay never spawns blocking tasks")
                }
                ActivityHookError::Store(source) => RepairError::Activity(source),
            })?;
        runtime
            .block_on(onchain_sends::replay_event(kv, activity, &event, &ask))
            .map_err(|source| match source {
                SettleError::Activity { source, .. } => RepairError::Activity(*source),
                SettleError::Kv(source) => RepairError::Kv(source),
                source => RepairError::OnchainSend(source),
            })?;
        runtime
            .block_on(splice_in::replay_event(kv, activity, channels, &event))
            .map_err(|err| match err {
                SpliceInStoreError::Activity { source, .. } => RepairError::Activity(*source),
                SpliceInStoreError::Kv(source) => RepairError::Kv(source),
            })?;
        event_handled().map_err(RepairError::EventHandled)?;
    }
    Ok(())
}

/// Replays and acknowledges queued LDK events before `Node::start` (spec 04).
pub(crate) fn replay_queued_events(
    node: &Node,
    kv: &KvStore,
    activity: &ActivityStore,
    runtime: &Handle,
) -> Result<(), RepairError> {
    let channels = node.list_channels();
    replay_queued_events_with(
        kv,
        activity,
        &channels,
        runtime,
        node,
        || node.next_event(),
        || runtime.block_on(node.event_handled_async()),
        |payment_hash| send_failure(node, payment_hash),
        |id, query| onchain_sends::send_view_on_node(node, id, query),
    )
}

/// The time now, since the Unix epoch.
fn now() -> Result<Duration, Unhandled> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(Unhandled::Clock)
}

/// Phase 3 of three-phase expiry: emits `InvoiceExpired` and re-arms `Open` on success (spec 04).
fn apply_expiry_outcomes(
    result: Result<Vec<(PaymentHash, ExpiryOutcome)>, ExpireBatchError>,
    deadlines: &mut Deadlines<PaymentHash>,
    sender: &broadcast::Sender<WalletEvent>,
) -> Result<(), Unhandled> {
    let outcomes = result.map_err(|err| match err {
        ExpireBatchError::Clock(source) => Unhandled::Clock(source),
        ExpireBatchError::Failed {
            payment_hashes,
            source,
        } => Unhandled::Expiry {
            payment_hashes,
            source,
        },
        ExpireBatchError::Unfinished {
            payment_hashes,
            source,
        } => Unhandled::ExpiryUnfinished {
            payment_hashes,
            source,
        },
    })?;
    for (payment_hash, outcome) in outcomes {
        match outcome {
            ExpiryOutcome::Expired => {
                let _ = sender.send(WalletEvent::InvoiceExpired { payment_hash });
            }
            ExpiryOutcome::Open(deadline) => deadlines.add(payment_hash, deadline),
        }
    }
    Ok(())
}

/// Expires due invoices via three-phase expiry (spec 04).
async fn expire(
    node: &Arc<Node>,
    kv: &KvStore,
    deadlines: &mut Deadlines<PaymentHash>,
    sender: &broadcast::Sender<WalletEvent>,
) -> Result<(), Unhandled> {
    let due = deadlines.due(now()?);
    if due.is_empty() {
        return Ok(());
    }
    let node = Arc::clone(node);
    let result = invoices::expire_due_with(
        kv,
        &due,
        || SystemTime::now().duration_since(UNIX_EPOCH),
        |valid| async move {
            Handle::current()
                .spawn_blocking(move || {
                    valid
                        .into_iter()
                        .map(|bolt11| {
                            let lookup = node.inbound_payment_by_hash(&bolt11.payment_hash())?;
                            Ok((bolt11, lookup))
                        })
                        .collect::<Result<Vec<_>, _>>()
                })
                .await
                .map_err(BatchLookupError::Unfinished)?
                .map_err(BatchLookupError::Payments)
        },
    )
    .await;
    apply_expiry_outcomes(result, deadlines, sender)
}

fn output_confirmation(output: &UnspentOutput) -> DepositConfirmation {
    match output.confirmation_status {
        ConfirmationStatus::Confirmed { .. } => DepositConfirmation::Confirmed,
        ConfirmationStatus::Unconfirmed => DepositConfirmation::Unconfirmed,
    }
}

/// Confirmation state per external unspent txid; `Confirmed` wins if outputs ever disagree.
pub(crate) fn seed_seen_deposits(unspent: &[UnspentOutput]) -> HashMap<Txid, DepositConfirmation> {
    unspent
        .iter()
        .filter(|output| !output.is_internal)
        .fold(HashMap::new(), |mut seen, output| {
            let status = output_confirmation(output);
            seen.entry(output.outpoint.txid)
                .and_modify(|existing| {
                    if status == DepositConfirmation::Confirmed {
                        *existing = DepositConfirmation::Confirmed;
                    }
                })
                .or_insert(status);
            seen
        })
}

fn is_external_deposit(synced: &OnchainSyncedTx) -> bool {
    synced.direction == PaymentDirection::Inbound && synced.tx_type.is_none()
}

/// Spec 03, Events (`onchain_received`): emits newly seen or confirmed external deposits.
fn detect_onchain_received(
    seen: &mut HashMap<Txid, DepositConfirmation>,
    synced_txs: &[OnchainSyncedTx],
    unspent: &[UnspentOutput],
) -> Vec<(Txid, DepositConfirmation)> {
    let current = seed_seen_deposits(unspent);
    let emitted = synced_txs
        .iter()
        .filter(|synced| is_external_deposit(synced))
        .filter_map(|synced| {
            let status = *current.get(&synced.txid)?;
            let previous = seen.insert(synced.txid, status);
            let emit = matches!(
                (previous, status),
                (None, _)
                    | (
                        Some(DepositConfirmation::Unconfirmed),
                        DepositConfirmation::Confirmed
                    )
            );
            emit.then_some((synced.txid, status))
        })
        .collect();
    seen.retain(|txid, _| current.contains_key(txid));
    emitted
}

#[cfg(test)]
pub(crate) fn detect_onchain_received_for_test(
    seen: &mut HashMap<Txid, DepositConfirmation>,
    synced_txs: &[OnchainSyncedTx],
    unspent: &[UnspentOutput],
) -> Vec<(Txid, DepositConfirmation)> {
    detect_onchain_received(seen, synced_txs, unspent)
}

/// What the loop keeps from one event to the next.
struct LoopState {
    activity: ActivityStore,
    deadlines: Deadlines<PaymentHash>,
    driver: Driver,
    hand_offs: HandOffs,
    index_scan: IndexScanTask,
    max_activity_entries: MaxActivityEntries,
    pending_reconcile_candidate: Option<PendingCandidate>,
    queued_onchain_send_events: mpsc::UnboundedReceiver<OnchainSendEvent>,
    seen_deposits: HashMap<Txid, DepositConfirmation>,
    splice_in_config: SpliceInConfig,
    wallet_started_at_secs: u64,
}

/// The loop's work from start to stop; it ends, with why, only on a failure.
async fn handle(
    node: &Arc<Node>,
    kv: &KvStore,
    startup: StartupState,
    driver: Driver,
    sender: &broadcast::Sender<WalletEvent>,
    stop: &mut watch::Receiver<bool>,
    new_deadlines: &mut mpsc::Receiver<(PaymentHash, Duration)>,
) -> Result<(), Unhandled> {
    let mut deadlines = Deadlines::default();
    for (payment_hash, deadline) in startup.deadlines {
        deadlines.add(payment_hash, deadline);
    }
    let splice_in_config = driver.config;
    let mut state = LoopState {
        activity: startup.activity,
        deadlines,
        driver,
        hand_offs: startup.hand_offs,
        index_scan: startup.index_scan,
        max_activity_entries: startup.max_activity_entries,
        pending_reconcile_candidate: None,
        queued_onchain_send_events: startup.queued_onchain_send_events,
        seen_deposits: startup.seen_deposits,
        splice_in_config,
        wallet_started_at_secs: startup.wallet_started_at_secs,
    };
    for splice_event in startup.splice_events {
        let _ = sender.send(WalletEvent::from(splice_event));
    }
    if let Some(splice_event) = splice_in::drive(node, kv, &state.activity, &mut state.driver)
        .await
        .map_err(Unhandled::SpliceIn)?
    {
        let _ = sender.send(WalletEvent::from(splice_event));
    }
    loop {
        // First on every pass, so a run of ready events cannot hold an expiry back.
        expire(node, kv, &mut state.deadlines, sender).await?;
        let wait = state.deadlines.wait(now()?);
        // Told to stop only between events, so no record is half done when the node stops.
        let event = tokio::select! {
            biased;
            _ = stop.changed() => return Ok(()),
            Some(send_event) = state.queued_onchain_send_events.recv() => {
                let _ = sender.send(WalletEvent::from(send_event));
                continue;
            }
            Some((payment_hash, deadline)) = new_deadlines.recv() => {
                state.deadlines.add(payment_hash, deadline);
                continue;
            }
            () = tokio::time::sleep(wait.unwrap_or_default()), if wait.is_some() => continue,
            starting = state.driver.queued() => {
                if let Some(splice_event) =
                    splice_in::start(node, kv, &state.activity, &mut state.driver, starting)
                        .await
                        .map_err(Unhandled::SpliceIn)?
                {
                    let _ = sender.send(WalletEvent::from(splice_event));
                }
                continue;
            }
            event = node.next_event_async() => event,
        };
        on_event(node, kv, &mut state, sender, &event, async || {
            node.event_handled_async().await
        })
        .await?;
    }
}

fn triggers_activity_reconcile(event: &Event) -> bool {
    matches!(
        event,
        Event::ChannelClosed { .. }
            | Event::ChannelReady { .. }
            | Event::OnchainWalletSynced { .. }
            | Event::PaymentFailed { .. }
            | Event::PaymentReceived { .. }
            | Event::PaymentSuccessful { .. }
            | Event::SpliceDiscarded { .. }
            | Event::SpliceNegotiationFailed { .. }
            | Event::SpliceTxStatusChanged { .. }
    )
}

/// Applies `event` to the wallet, then calls `acknowledge`, unless applying it failed.
async fn on_event(
    node: &Arc<Node>,
    kv: &KvStore,
    state: &mut LoopState,
    sender: &broadcast::Sender<WalletEvent>,
    event: &Event,
    acknowledge: impl AsyncFnOnce() -> Result<(), NodeError>,
) -> Result<(), Unhandled> {
    if let Some(event) = translate(event) {
        if let WalletEvent::PaymentReceived { payment_hash } = event {
            state.deadlines.remove(payment_hash);
        }
        // Recorded first, so a subscriber reading on the event finds it, and because
        // `splice_in::handle_event` below holds a deposit while a paid invoice's row remains.
        record(node, kv, event).await?;
        // None subscribed is no failure: what changed is in the store.
        let _ = sender.send(event);
    }
    if let Event::OnchainWalletSynced { txs, .. } = event
        && !txs.is_empty()
    {
        let node_for_unspent = Arc::clone(node);
        let unspent = Handle::current()
            .spawn_blocking(move || node_for_unspent.onchain_payment().list_unspent())
            .await
            .map_err(Unhandled::ListUnspent)?;
        // Before `splice_in::handle_event`: spec 03 orders this sync's `onchain_received` first.
        for (txid, status) in detect_onchain_received(&mut state.seen_deposits, txs, &unspent) {
            let _ = sender.send(WalletEvent::OnchainReceived { txid, status });
        }
    }
    let closed_type =
        activity::handle_node_event(node, kv, &state.activity, event, activity::unix_now_secs())
            .await
            .map_err(|err| match err {
                ActivityHookError::Node(source) => Unhandled::ActivityNode(source),
                ActivityHookError::Shutdown(source) => Unhandled::ActivityUnfinished(source),
                ActivityHookError::Store(source) => Unhandled::Activity(source),
            })?;
    let onchain_send_events = onchain_sends::handle_event(node, kv, &state.activity, event)
        .await
        .map_err(Unhandled::OnchainSend)?;
    for splice_event in splice_in::handle_event(node, kv, &state.activity, &mut state.driver, event)
        .await
        .map_err(Unhandled::SpliceIn)?
    {
        let _ = sender.send(WalletEvent::from(splice_event));
    }
    // An event not yet marked handled replays on the next start, which subscribers
    // reading the store take in their stride.
    acknowledge().await.map_err(Unhandled::EventHandled)?;
    if let (Event::ChannelClosed { channel_id, .. }, Some(closing_type)) = (event, closed_type) {
        let _ = sender.send(WalletEvent::ChannelClosed {
            channel_id: *channel_id,
            closing_type,
        });
    }
    // After `acknowledge`: `SpliceNegotiationFailed` stays pending in LDK until handled, so a
    // subscriber reading on `onchain_payment_failed` would otherwise still see `negotiating`.
    while let Ok(send_event) = state.queued_onchain_send_events.try_recv() {
        let _ = sender.send(WalletEvent::from(send_event));
    }
    for send_event in onchain_send_events {
        let _ = sender.send(WalletEvent::from(send_event));
    }
    // Background index retry, pruning, and reconciliation run strictly after acknowledgement.
    if !state.activity.index_snapshot().await.index_ready {
        state.index_scan.spawn(
            &Handle::current(),
            state.activity.clone(),
            "activity index scan retry",
        );
    }
    if let Err(err) = state
        .activity
        .run_checkpoint_step(state.max_activity_entries, activity::unix_now_secs())
        .await
    {
        log::warn!("activity checkpoint step failed: {err}");
    }
    if triggers_activity_reconcile(event) {
        match balance::reconcile_balance_snapshot(
            node,
            kv,
            &state.hand_offs,
            state.splice_in_config,
        )
        .await
        {
            Ok(snapshot) => {
                if let Err(err) = activity::reconcile_after_ack(
                    node,
                    kv,
                    &state.activity,
                    snapshot,
                    state.wallet_started_at_secs,
                    &mut state.pending_reconcile_candidate,
                    activity::unix_now_secs(),
                )
                .await
                {
                    log::warn!("activity settled reconciliation failed: {err}");
                }
            }
            Err(err) => {
                log::warn!("reading balance snapshot for activity reconciliation failed: {err}");
            }
        }
    }
    Ok(())
}

/// Waits for the loop's `work` to end, then records how before `sender` drops, so every
/// subscriber that sees the end finds why; a panic in `work` is kept as its end, not resumed.
async fn run(
    work: JoinHandle<Result<(), Unhandled>>,
    sender: broadcast::Sender<WalletEvent>,
    end: Arc<OnceLock<End>>,
) {
    let ended = match work.await {
        Err(source) => End::Failed(Arc::new(Unhandled::LoopUnfinished(source))),
        Ok(Err(unhandled)) => End::Failed(Arc::new(unhandled)),
        Ok(Ok(())) => End::Stopped,
    };
    let _ = end.set(ended);
    drop(sender);
}

impl Wallet {
    /// The wallet's events from now on, to every subscriber, until its node stops.
    pub fn subscribe(&self) -> Subscription {
        self.events.subscribe()
    }

    /// Why the wallet's event loop ended, once it has; a subscription made then ends at once.
    pub fn events_ended(&self) -> Option<EventsEnded> {
        self.events.ended()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use tender_core::fee_rate::{FeeRate, MaxSpliceInFeeRate};
    use tender_core::onchain_send::{Amount, FeeSelection};
    use tender_core::splice_in::MaxSpliceInFeeShare;
    use tender_ldk_engine::UserChannelId;
    use tender_ldk_engine::bitcoin::hashes::Hash as _;
    use tender_ldk_engine::bitcoin::{Address, OutPoint};
    use tender_ldk_engine::lightning::events::PaymentFailureReason;
    use tender_ldk_engine::lightning::io;
    use tender_ldk_engine::lightning::util::persist::{
        KVStoreSync, PageToken, PaginatedKVStoreSync, PaginatedKVStoreSyncWrapper,
        PaginatedListResponse,
    };

    use super::*;
    use crate::kv::{Capacity, Memory};
    use crate::onchain_sends::tests::begin_unasked;
    use crate::onchain_sends::{OnchainSendId, Recorded, Request, SignedVersion};
    use crate::splice_in::tests::usable_channel;

    const HASH: PaymentHash = PaymentHash([1; 32]);

    /// A failed send's record as older code wrote it, with no reason of the node's.
    #[expect(
        clippy::unnecessary_wraps,
        reason = "the shape of a read of the node's record"
    )]
    fn legacy(_: PaymentHash) -> Result<Option<FailureProvenance>, NodeError> {
        Ok(Some(FailureProvenance::Legacy))
    }

    #[expect(
        clippy::unnecessary_wraps,
        reason = "matches replay_queued_events_with's ask callback"
    )]
    fn no_splices(_: OnchainSendId, _: SendQuery) -> Result<SendView, SettleError> {
        Ok(SendView::default())
    }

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
                reason: Reason::from_ldk(Some(PaymentFailureReason::RouteNotFound)),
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
    fn a_reason_failed_back_reads_back_from_its_record_form() {
        let every = [
            FailedBack::Overcharged {
                withheld: Msat(2_000_000),
                quoted: Msat(1_000_000),
            },
            FailedBack::Refused(Refusal::Circular),
            FailedBack::Refused(Refusal::Duplicate),
            FailedBack::Refused(Refusal::Other),
            FailedBack::Refused(Refusal::UnexpectedFee { withheld: Msat(5) }),
            FailedBack::Refused(Refusal::UnknownHash),
            FailedBack::Refused(Refusal::UnknownPreimage),
            FailedBack::Refused(Refusal::UnknownRequiredTlv),
        ];
        for reason in every {
            assert_eq!(reason.to_string().parse(), Ok(reason), "{reason}");
        }
        assert_eq!(every[0].to_string(), "lsp_overcharged 2000000 1000000");
    }

    #[test]
    fn a_record_form_with_missing_extra_or_bad_fields_is_refused() {
        for refused in [
            "",
            "lsp_overcharged 2000000",
            "lsp_overcharged 2000000 1000000 7",
            "unexpected_skimmed_fee",
            "other 5",
            "other  ",
            "Other",
            "no_such_reason",
        ] {
            assert_eq!(
                refused.parse::<FailedBack>(),
                Err(NotFailedBack::Form(refused.to_string())),
                "{refused}"
            );
        }
    }

    #[test]
    fn a_record_form_with_an_amount_that_is_not_one_says_why() {
        let text = "lsp_overcharged 18446744073709551616 1";
        assert!(matches!(
            text.parse::<FailedBack>(),
            Err(NotFailedBack::Amount {
                source: NotMsat::TooLarge(_),
                ..
            })
        ));
        assert!(matches!(
            "lsp_overcharged +2 1".parse::<FailedBack>(),
            Err(NotFailedBack::Amount {
                source: NotMsat::NotDigits(_),
                ..
            })
        ));
    }

    #[test]
    fn a_reason_is_named_in_snake_case() {
        assert_eq!(
            FailedBack::from(PaymentReceiveFailureReason::UnknownPaymentHash).code(),
            "unknown_payment_hash"
        );
        assert_eq!(
            FailedBack::from(PaymentReceiveFailureReason::DuplicatePayment).code(),
            "duplicate_payment"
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
            Reason::from_ldk(Some(PaymentFailureReason::RouteNotFound)).code(),
            "route_not_found"
        );
        assert_eq!(Reason::from_ldk(None).code(), "unknown");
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

    async fn stopped(mut stop: watch::Receiver<bool>) -> Result<(), Unhandled> {
        let _ = stop.changed().await;
        Ok(())
    }

    async fn failed(_: watch::Receiver<bool>) -> Result<(), Unhandled> {
        Err(Unhandled::Clock(
            UNIX_EPOCH
                .duration_since(UNIX_EPOCH + Duration::from_secs(1))
                .unwrap_err(),
        ))
    }

    async fn panicked(_: watch::Receiver<bool>) -> Result<(), Unhandled> {
        panic!("the loop's work panicked")
    }

    /// Events whose loop does `work` in place of handling a node's.
    fn events_doing<F>(work: impl FnOnce(watch::Receiver<bool>) -> F) -> Events
    where
        F: Future<Output = Result<(), Unhandled>> + Send + 'static,
    {
        let end = Arc::new(OnceLock::new());
        let (sender, template) = broadcast::channel(BACKLOG);
        let (stop, stopping) = watch::channel(false);
        let (deadlines, _) = mpsc::channel(DEADLINE_CAPACITY);
        let task = tokio::spawn(run(tokio::spawn(work(stopping)), sender, Arc::clone(&end)));
        Events {
            running: Some(Running { task, stop }),
            deadlines,
            end,
            template,
        }
    }

    /// How a loop doing `work` ended, told to stop first if `stop`.
    fn ended_doing<F>(work: impl FnOnce(watch::Receiver<bool>) -> F, stop: bool) -> EventsEnded
    where
        F: Future<Output = Result<(), Unhandled>> + Send + 'static,
    {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let mut events = events_doing(work);
            let mut subscription = events.subscribe();
            assert!(events.ended().is_none(), "ended while running");
            if stop {
                events.end().unwrap().await;
            }
            assert_eq!(subscription.next().await, Next::Ended);
            events.ended().unwrap()
        })
    }

    #[test]
    fn a_loop_told_to_stop_ends_with_no_error() {
        assert!(ended_doing(stopped, true).source.is_none());
    }

    #[test]
    fn a_loop_that_failed_ends_with_its_error() {
        let ended = ended_doing(failed, false);
        assert!(matches!(ended.source.as_deref(), Some(Unhandled::Clock(_))));
    }

    #[test]
    fn a_loop_that_panicked_ends_with_the_panic() {
        let ended = ended_doing(panicked, false);
        assert!(matches!(
            ended.source.as_deref(),
            Some(Unhandled::LoopUnfinished(error)) if error.is_panic()
        ));
    }

    #[test]
    fn a_loop_that_fails_once_told_to_stop_is_read_as_failed_once_it_has_ended() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let unhandled = runtime.block_on(async {
            let mut events = events_doing(|mut stop| async move {
                let _ = stop.changed().await;
                failed(stop).await
            });
            events.end().unwrap().await;
            events.unhandled()
        });
        assert!(matches!(unhandled.as_deref(), Some(Unhandled::Clock(_))));
    }

    #[test]
    fn a_loop_told_to_stop_is_read_as_stopped_once_it_has_ended() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let unhandled = runtime.block_on(async {
            let mut events = events_doing(stopped);
            events.end().unwrap().await;
            events.unhandled()
        });
        assert!(unhandled.is_none());
    }

    #[test]
    fn a_loop_dropped_with_its_runtime_ends_as_dropped() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let events = runtime.block_on(async { events_doing(stopped) });
        drop(runtime);
        assert!(matches!(
            events.ended().unwrap().source.as_deref(),
            Some(Unhandled::LoopDropped)
        ));
    }

    #[test]
    fn ended_events_are_transient() {
        assert_eq!(EventsEnded { source: None }.kind(), ErrorKind::Transient);
    }

    #[test]
    fn a_full_deadline_channel_waits_until_a_slot_frees_or_the_loop_ends() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (sender, mut receiver) = mpsc::channel(DEADLINE_CAPACITY);
            for i in 0..DEADLINE_CAPACITY {
                let permit = reserve(&sender).await.unwrap();
                permit.send(HASH, Duration::from_secs(i as u64));
            }
            let sender_waiting = sender.clone();
            let waiting = tokio::spawn(async move { reserve(&sender_waiting).await });
            tokio::task::yield_now().await;
            assert!(!waiting.is_finished());
            assert_eq!(receiver.recv().await, Some((HASH, Duration::from_secs(0))));
            let permit = waiting.await.unwrap().unwrap();
            permit.send(HASH, Duration::from_secs(DEADLINE_CAPACITY as u64));
            drop(receiver);
            assert!(reserve(&sender).await.is_none());
        });
    }

    #[test]
    fn phase3_emits_expired_and_rearms_open_on_success_and_emits_nothing_on_error() {
        let hash_a = PaymentHash([1; 32]);
        let hash_b = PaymentHash([2; 32]);
        let hash_c = PaymentHash([3; 32]);
        let hash_open = PaymentHash([4; 32]);
        let later = Duration::from_mins(150);
        let (sender, template) = broadcast::channel::<WalletEvent>(BACKLOG);
        let mut subscription = Subscription(template.resubscribe());
        let mut deadlines = Deadlines::default();

        apply_expiry_outcomes(
            Ok(vec![
                (hash_a, ExpiryOutcome::Expired),
                (hash_open, ExpiryOutcome::Open(later)),
            ]),
            &mut deadlines,
            &sender,
        )
        .unwrap();

        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        assert_eq!(
            runtime.block_on(subscription.next()),
            Next::Event(WalletEvent::InvoiceExpired {
                payment_hash: hash_a
            })
        );
        assert_eq!(
            deadlines.due(later + Duration::from_secs(1)),
            vec![hash_open]
        );

        let err = apply_expiry_outcomes(
            Err(ExpireBatchError::Failed {
                payment_hashes: vec![hash_b, hash_c],
                source: RecordError::Payments(NodeError::NotRunning),
            }),
            &mut deadlines,
            &sender,
        )
        .unwrap_err();
        assert!(matches!(
            &err,
            Unhandled::Expiry {
                payment_hashes,
                source: RecordError::Payments(NodeError::NotRunning),
            } if payment_hashes == &[hash_b, hash_c]
        ));
        let rendered = err.to_string();
        assert!(rendered.contains(&hash_b.to_string()), "{rendered}");
        assert!(rendered.contains(&hash_c.to_string()), "{rendered}");

        let unfinished = apply_expiry_outcomes(
            Err(ExpireBatchError::Unfinished {
                payment_hashes: vec![hash_a, hash_b],
                source: crate::cancelled(),
            }),
            &mut deadlines,
            &sender,
        )
        .unwrap_err();
        assert!(matches!(
            &unfinished,
            Unhandled::ExpiryUnfinished { payment_hashes, .. }
                if payment_hashes == &[hash_a, hash_b]
        ));
        let rendered = unfinished.to_string();
        assert!(rendered.contains(&hash_a.to_string()), "{rendered}");
        assert!(rendered.contains(&hash_b.to_string()), "{rendered}");
        drop(sender);
        assert_eq!(runtime.block_on(subscription.next()), Next::Ended);
    }

    #[test]
    fn event_loop_passes_over_corrupt_send_record_without_overwriting() {
        let kv = KvStore::in_memory();
        let key = kv::payment_hash_key(HASH);
        let raw = [&[2_u8], b"route_not_found".as_slice()].concat();

        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            kv.write(kv::PRIMARY, kv::SENDS_SECONDARY, &key, raw.clone())
                .await
                .unwrap();
            apply_record(
                &kv,
                WalletEvent::PaymentFailed {
                    payment_hash: HASH,
                    reason: Reason::from_ldk(Some(PaymentFailureReason::RouteNotFound)),
                },
                Some(FailureProvenance::Legacy),
            )
            .await
            .unwrap();
            assert_eq!(
                kv.read_optional(kv::PRIMARY, kv::SENDS_SECONDARY, &key)
                    .await
                    .unwrap(),
                Some(raw)
            );
        });
    }

    #[test]
    fn startup_replay_persists_before_acknowledging_each_event() {
        use std::cell::RefCell;
        use std::collections::VecDeque;

        use tender_ldk_engine::bitcoin::secp256k1::{Secp256k1, SecretKey};
        use tender_ldk_engine::lightning_invoice::{Currency, InvoiceBuilder};
        use tender_ldk_engine::lightning_types::payment::PaymentSecret;

        let secp = Secp256k1::new();
        let secret_key = SecretKey::from_slice(&[0x42; 32]).unwrap();
        let inv_hash = PaymentHash([2; 32]);
        let bolt11 = InvoiceBuilder::new(Currency::Regtest)
            .description("replay".to_string())
            .payment_hash(inv_hash)
            .payment_secret(PaymentSecret([8; 32]))
            .current_timestamp()
            .min_final_cltv_expiry_delta(144)
            .build_signed(|digest| secp.sign_ecdsa_recoverable(digest, &secret_key))
            .unwrap();

        let kv = KvStore::in_memory();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let handle = runtime.handle();
        handle
            .block_on(invoices::record(&kv, &bolt11, Capacity::Existing))
            .unwrap();

        let queued = RefCell::new(VecDeque::from([
            Event::PaymentReceiveFailed {
                payment_hash: inv_hash,
                reason: PaymentReceiveFailureReason::ExcessiveSkimmedFee {
                    counterparty_skimmed_fee_msat: 2_000_000,
                    max_total_opening_fee_msat: 1_000_000,
                },
            },
            Event::PaymentReceived {
                payment_id: PaymentId([2; 32]),
                payment_hash: inv_hash,
                amount_msat: 50_000_000,
                custom_records: Vec::new(),
                claim_id: None,
                counterparty_skimmed_fee_msat: None,
            },
            Event::PaymentFailed {
                payment_id: PaymentId([3; 32]),
                payment_hash: Some(HASH),
                reason: Some(PaymentFailureReason::RouteNotFound),
            },
            Event::PaymentFailed {
                payment_id: PaymentId([4; 32]),
                payment_hash: None,
                reason: None,
            },
        ]));
        let acks = std::cell::Cell::new(0usize);
        let activity = ActivityStore::new(kv.clone());
        replay_queued_events_with(
            &kv,
            &activity,
            &[],
            handle,
            &NoopSource,
            || queued.borrow().front().cloned(),
            || {
                acks.set(acks.get() + 1);
                match acks.get() {
                    1 => assert!(
                        handle
                            .block_on(kv.invoice(inv_hash))
                            .unwrap()
                            .unwrap()
                            .failure
                            .is_some()
                    ),
                    2 => {
                        assert_eq!(
                            handle
                                .block_on(kv.invoice(inv_hash))
                                .unwrap()
                                .unwrap()
                                .failure,
                            None
                        );
                        assert_eq!(
                            handle.block_on(kv.read_open_invoice(inv_hash)).unwrap(),
                            None
                        );
                    }
                    3 => assert_eq!(
                        handle.block_on(kv.send_failure(HASH)).unwrap(),
                        Some(Reason::from_ldk(Some(PaymentFailureReason::RouteNotFound)))
                    ),
                    _ => {}
                }
                queued.borrow_mut().pop_front();
                Ok(())
            },
            legacy,
            no_splices,
        )
        .unwrap();
        assert_eq!(acks.get(), 4);
    }

    struct NoopSource;

    impl ActivitySource for NoopSource {
        fn best_block_height(&self) -> u32 {
            0
        }

        fn list_balances(&self) -> tender_ldk_engine::BalanceDetails {
            tender_ldk_engine::BalanceDetails {
                total_onchain_balance_sats: 0,
                spendable_onchain_balance_sats: 0,
                total_anchor_channels_reserve_sats: 0,
                total_lightning_balance_sats: 0,
                lightning_balances: Vec::new(),
                pending_balances_from_channel_closures: Vec::new(),
            }
        }

        fn list_channels(&self) -> Vec<ChannelDetails> {
            Vec::new()
        }

        fn list_unspent(&self) -> Vec<UnspentOutput> {
            Vec::new()
        }

        fn payment_record(
            &self,
            _payment_id: &PaymentId,
        ) -> Result<Option<tender_ldk_engine::payment::PaymentRecord>, NodeError> {
            Ok(None)
        }

        fn tx_status(&self, _txid: &Txid) -> Option<tender_ldk_engine::payment::OnchainTxStatus> {
            None
        }

        fn tx_wallet_delta(&self, _txid: &Txid) -> Option<tender_ldk_engine::WalletTxDelta> {
            None
        }
    }

    #[test]
    fn startup_replay_passes_over_corrupt_send_record_and_acknowledges_event() {
        use std::cell::RefCell;
        use std::collections::VecDeque;

        let kv = KvStore::in_memory();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let handle = runtime.handle();

        let corrupt_hash = PaymentHash([9; 32]);
        let corrupt_key = kv::payment_hash_key(corrupt_hash);
        let raw = vec![2, 0];
        handle
            .block_on(kv.write(kv::PRIMARY, kv::SENDS_SECONDARY, &corrupt_key, raw.clone()))
            .unwrap();
        let queued = RefCell::new(VecDeque::from([Event::PaymentFailed {
            payment_id: PaymentId([5; 32]),
            payment_hash: Some(corrupt_hash),
            reason: Some(PaymentFailureReason::RouteNotFound),
        }]));
        let acks = std::cell::Cell::new(0usize);
        let activity = ActivityStore::new(kv.clone());
        replay_queued_events_with(
            &kv,
            &activity,
            &[],
            handle,
            &NoopSource,
            || queued.borrow().front().cloned(),
            || {
                acks.set(acks.get() + 1);
                queued.borrow_mut().pop_front();
                Ok(())
            },
            legacy,
            no_splices,
        )
        .unwrap();
        assert_eq!(acks.get(), 1);
        assert_eq!(
            handle
                .block_on(kv.read_optional(kv::PRIMARY, kv::SENDS_SECONDARY, &corrupt_key))
                .unwrap(),
            Some(raw)
        );
    }

    const SEND: OnchainSendId = OnchainSendId([4; 32]);

    /// Begins an attempt at [`SEND`] in `kv`, and returns the event of its signature as `txid`.
    fn signature_of_a_send(kv: &KvStore, handle: &Handle, txid: Txid) -> Event {
        let request = Request {
            address: "bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080"
                .parse::<Address<_>>()
                .unwrap()
                .assume_checked(),
            amount: Amount::All,
            fee: FeeSelection::default(),
        };
        let estimate = FeeRate::from_sat_per_kwu(500);
        let user_splice_id = handle.block_on(begin_unasked(kv, SEND, request, estimate));
        let channel = usable_channel();
        Event::SpliceNegotiated {
            channel_id: channel.channel_id,
            user_channel_id: UserChannelId(42),
            counterparty_node_id: channel.counterparty.node_id,
            new_funding_txo: OutPoint::new(txid, 0),
            user_splice_id: Some(user_splice_id),
        }
    }

    /// A store in memory that fails every write while told to.
    struct Refusing {
        memory: Arc<Memory>,
        is_refusing: Arc<AtomicBool>,
    }

    impl KVStoreSync for Refusing {
        fn read(&self, primary: &str, secondary: &str, key: &str) -> io::Result<Vec<u8>> {
            self.memory.read(primary, secondary, key)
        }

        fn write(&self, primary: &str, secondary: &str, key: &str, buf: Vec<u8>) -> io::Result<()> {
            if self.is_refusing.load(Ordering::SeqCst) {
                return Err(io::Error::new(io::ErrorKind::Other, "refused"));
            }
            self.memory.write(primary, secondary, key, buf)
        }

        fn remove(&self, primary: &str, secondary: &str, key: &str, lazy: bool) -> io::Result<()> {
            self.memory.remove(primary, secondary, key, lazy)
        }

        fn list(&self, primary: &str, secondary: &str) -> io::Result<Vec<String>> {
            self.memory.list(primary, secondary)
        }
    }

    impl PaginatedKVStoreSync for Refusing {
        fn list_paginated(
            &self,
            primary: &str,
            secondary: &str,
            page_token: Option<PageToken>,
        ) -> io::Result<PaginatedListResponse> {
            self.memory.list_paginated(primary, secondary, page_token)
        }
    }

    /// A built node whose chain source is unreachable.
    fn offline_node() -> Arc<Node> {
        let mut builder =
            tender_ldk_engine::Builder::from_config(tender_ldk_engine::config::Config {
                network: tender_ldk_engine::bitcoin::Network::Regtest,
                ..tender_ldk_engine::config::Config::default()
            });
        builder.set_log_facade_logger();
        builder.set_chain_source_esplora("http://127.0.0.1:1".to_string(), None);
        Arc::new(
            builder
                .build_with_store(
                    crate::Mnemonic::from_entropy(&[7; 16]).unwrap().entropy(),
                    PaginatedKVStoreSyncWrapper(Arc::new(Memory::default())),
                )
                .unwrap(),
        )
    }

    fn loop_state(kv: &KvStore) -> LoopState {
        let config = SpliceInConfig {
            lsp: usable_channel().counterparty.node_id,
            max_splice_in_fee_rate: MaxSpliceInFeeRate::default(),
            max_splice_in_fee_share: MaxSpliceInFeeShare::default(),
        };
        LoopState {
            activity: ActivityStore::new(kv.clone()),
            deadlines: Deadlines::default(),
            driver: Driver::new(config, SpliceSlot::default()),
            hand_offs: HandOffs::new(crate::StuckSendAfter::default()),
            index_scan: IndexScanTask::default(),
            max_activity_entries: MaxActivityEntries::default(),
            pending_reconcile_candidate: None,
            queued_onchain_send_events: kv.onchain_sends.attach_events(),
            seen_deposits: HashMap::new(),
            splice_in_config: config,
            wallet_started_at_secs: 0,
        }
    }

    #[test]
    fn a_running_nodes_signature_of_a_send_is_acknowledged_only_once_it_is_recorded() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let handle = runtime.handle();
        let is_refusing = Arc::new(AtomicBool::new(false));
        let kv = KvStore::from_store(PaginatedKVStoreSyncWrapper(Arc::new(Refusing {
            memory: Arc::new(Memory::default()),
            is_refusing: Arc::clone(&is_refusing),
        })));
        let txid = Txid::from_byte_array([9; 32]);
        let signed = signature_of_a_send(&kv, handle, txid);

        let node = offline_node();
        let mut state = loop_state(&kv);
        let (sender, mut receiver) = broadcast::channel(BACKLOG);

        is_refusing.store(true, Ordering::SeqCst);
        let refused = handle.block_on(on_event(
            &node,
            &kv,
            &mut state,
            &sender,
            &signed,
            async || panic!("acknowledged though it was not recorded"),
        ));
        assert!(matches!(
            refused,
            Err(Unhandled::OnchainSend(SettleError::Kv(KvError::Io { .. })))
        ));
        assert!(receiver.try_recv().is_err());

        is_refusing.store(false, Ordering::SeqCst);
        let outside = OnchainSendId([0x42; 32]);
        kv.onchain_sends.emit(OnchainSendEvent::Failed {
            id: outside,
            reason: OnchainSendFailure::Refused,
        });
        let mut is_acknowledged = false;
        let acknowledge = async || {
            assert!(receiver.try_recv().is_err());
            is_acknowledged = true;
            Ok(())
        };
        handle
            .block_on(on_event(
                &node,
                &kv,
                &mut state,
                &sender,
                &signed,
                acknowledge,
            ))
            .unwrap();
        assert!(is_acknowledged);
        assert_eq!(
            receiver.try_recv(),
            Ok(WalletEvent::OnchainPaymentFailed {
                id: outside,
                reason: OnchainSendFailure::Refused,
            })
        );
        assert_eq!(
            receiver.try_recv(),
            Ok(WalletEvent::OnchainPaymentConfirming { id: SEND, txid })
        );
        let recorded = handle.block_on(kv.onchain_send(SEND)).unwrap().unwrap();
        let Recorded::Signed(signed) = recorded.recorded else {
            panic!("acknowledged before it was recorded");
        };
        assert_eq!(
            signed.versions.iter().collect::<Vec<_>>(),
            [&SignedVersion { txid, cost: None }]
        );
    }

    #[test]
    fn a_failed_acknowledgement_is_awaited_and_ends_the_event_in_error() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let handle = runtime.handle();
        let kv = KvStore::in_memory();
        let signed = signature_of_a_send(&kv, handle, Txid::from_byte_array([9; 32]));
        let node = offline_node();
        let mut state = loop_state(&kv);
        let (sender, _) = broadcast::channel(BACKLOG);

        let unacknowledged = handle.block_on(on_event(
            &node,
            &kv,
            &mut state,
            &sender,
            &signed,
            async || {
                tokio::task::yield_now().await;
                Err(NodeError::PersistenceFailed)
            },
        ));
        assert!(matches!(
            unacknowledged,
            Err(Unhandled::EventHandled(NodeError::PersistenceFailed))
        ));
    }

    #[test]
    fn a_queued_signature_of_a_send_is_recorded_before_it_is_acknowledged_and_once_if_replayed() {
        let kv = KvStore::in_memory();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let handle = runtime.handle();
        let txid = Txid::from_byte_array([9; 32]);
        let signed = signature_of_a_send(&kv, handle, txid);
        for _ in 0..2 {
            // The acknowledgement fails, so the next start gets the event again.
            let replayed = replay_queued_events_with(
                &kv,
                &ActivityStore::new(kv.clone()),
                &[],
                handle,
                &NoopSource,
                || Some(signed.clone()),
                || {
                    let recorded = handle.block_on(kv.onchain_send(SEND)).unwrap().unwrap();
                    let Recorded::Signed(signed) = recorded.recorded else {
                        panic!("acknowledged before it was recorded");
                    };
                    assert_eq!(
                        signed.versions.iter().collect::<Vec<_>>(),
                        [&SignedVersion { txid, cost: None }]
                    );
                    Err(NodeError::PersistenceFailed)
                },
                legacy,
                no_splices,
            );
            assert!(matches!(
                replayed,
                Err(RepairError::EventHandled(NodeError::PersistenceFailed))
            ));
        }
    }

    #[test]
    fn startup_replay_stops_on_io_or_event_handled_error() {
        use std::cell::RefCell;
        use std::collections::VecDeque;

        use tender_ldk_engine::lightning::io;
        use tender_ldk_engine::lightning::util::persist::{
            KVStoreSync, PageToken, PaginatedKVStoreSync, PaginatedKVStoreSyncWrapper,
            PaginatedListResponse,
        };

        struct FailRead;

        impl KVStoreSync for FailRead {
            fn read(&self, _primary: &str, _secondary: &str, _key: &str) -> io::Result<Vec<u8>> {
                Err(io::Error::new(io::ErrorKind::Other, "injected read error"))
            }

            fn write(
                &self,
                _primary: &str,
                _secondary: &str,
                _key: &str,
                _buf: Vec<u8>,
            ) -> io::Result<()> {
                Ok(())
            }

            fn remove(
                &self,
                _primary: &str,
                _secondary: &str,
                _key: &str,
                _lazy: bool,
            ) -> io::Result<()> {
                Ok(())
            }

            fn list(&self, _primary: &str, _secondary: &str) -> io::Result<Vec<String>> {
                Ok(Vec::new())
            }
        }

        impl PaginatedKVStoreSync for FailRead {
            fn list_paginated(
                &self,
                _primary: &str,
                _secondary: &str,
                _page_token: Option<PageToken>,
            ) -> io::Result<PaginatedListResponse> {
                Ok(PaginatedListResponse {
                    keys: Vec::new(),
                    next_page_token: None,
                })
            }
        }

        let kv = KvStore::from_store(PaginatedKVStoreSyncWrapper(Arc::new(FailRead)));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let handle = runtime.handle();

        let failing_kv = RefCell::new(VecDeque::from([Event::PaymentFailed {
            payment_id: PaymentId([5; 32]),
            payment_hash: Some(HASH),
            reason: Some(PaymentFailureReason::RouteNotFound),
        }]));
        let acked = std::cell::Cell::new(false);
        let err = replay_queued_events_with(
            &kv,
            &ActivityStore::new(kv.clone()),
            &[],
            handle,
            &NoopSource,
            || failing_kv.borrow().front().cloned(),
            || {
                acked.set(true);
                failing_kv.borrow_mut().pop_front();
                Ok(())
            },
            legacy,
            no_splices,
        )
        .unwrap_err();
        assert!(!acked.get());
        assert!(matches!(err, RepairError::Kv(KvError::Io { .. })));

        let failing_ack = VecDeque::from([Event::PaymentFailed {
            payment_id: PaymentId([6; 32]),
            payment_hash: None,
            reason: None,
        }]);
        let err = replay_queued_events_with(
            &kv,
            &ActivityStore::new(kv.clone()),
            &[],
            handle,
            &NoopSource,
            || failing_ack.front().cloned(),
            || Err(NodeError::PersistenceFailed),
            legacy,
            no_splices,
        )
        .unwrap_err();
        assert!(matches!(
            err,
            RepairError::EventHandled(NodeError::PersistenceFailed)
        ));
    }

    #[test]
    fn a_send_failure_the_node_recorded_or_that_is_stale_writes_no_send_row() {
        use std::cell::RefCell;
        use std::collections::VecDeque;

        let kv = KvStore::in_memory();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let handle = runtime.handle();
        let route = Some(PaymentFailureReason::RouteNotFound);
        // A record failed by this node, then one a retry has made pending again.
        for failure in [Some(FailureProvenance::Recorded(None)), None] {
            let queued = RefCell::new(VecDeque::from([Event::PaymentFailed {
                payment_id: PaymentId(HASH.0),
                payment_hash: Some(HASH),
                reason: route,
            }]));
            let read = RefCell::new(Vec::new());
            replay_queued_events_with(
                &kv,
                &ActivityStore::new(kv.clone()),
                &[],
                handle,
                &NoopSource,
                || queued.borrow().front().cloned(),
                || {
                    queued.borrow_mut().pop_front();
                    Ok(())
                },
                |payment_hash| {
                    read.borrow_mut().push(payment_hash);
                    Ok(failure)
                },
                no_splices,
            )
            .unwrap();
            assert_eq!(read.into_inner(), [HASH]);
            assert_eq!(handle.block_on(kv.send_failure(HASH)).unwrap(), None);
        }
    }

    #[test]
    fn a_failed_read_of_the_nodes_record_stops_replay_before_the_ack() {
        let kv = KvStore::in_memory();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let acked = std::cell::Cell::new(false);
        let err = replay_queued_events_with(
            &kv,
            &ActivityStore::new(kv.clone()),
            &[],
            runtime.handle(),
            &NoopSource,
            || {
                Some(Event::PaymentFailed {
                    payment_id: PaymentId(HASH.0),
                    payment_hash: Some(HASH),
                    reason: None,
                })
            },
            || {
                acked.set(true);
                Ok(())
            },
            |_| Err(NodeError::PersistenceFailed),
            no_splices,
        )
        .unwrap_err();
        assert!(!acked.get());
        assert!(matches!(
            err,
            RepairError::Send {
                payment_hash: HASH,
                source: NodeError::PersistenceFailed
            }
        ));
    }

    fn replay_queue(
        kv: &KvStore,
        channels: &[ChannelDetails],
        handle: &Handle,
        events: Vec<Event>,
    ) -> usize {
        use std::cell::RefCell;
        use std::collections::VecDeque;

        let queued = RefCell::new(VecDeque::from(events));
        let acks = std::cell::Cell::new(0usize);
        replay_queued_events_with(
            kv,
            &ActivityStore::new(kv.clone()),
            channels,
            handle,
            &NoopSource,
            || queued.borrow().front().cloned(),
            || {
                acks.set(acks.get() + 1);
                queued.borrow_mut().pop_front();
                Ok(())
            },
            legacy,
            no_splices,
        )
        .unwrap();
        acks.get()
    }

    #[test]
    fn startup_replay_updates_and_removes_splice_in_records_and_skips_corrupt() {
        use tender_core::fee_rate::FeeRate;
        use tender_ldk_engine::bitcoin::hashes::Hash as _;
        use tender_ldk_engine::bitcoin::{OutPoint, Txid};
        use tender_ldk_engine::lightning::ln::types::ChannelId;
        use tender_ldk_engine::{
            SpliceDiscardReason, SpliceFailureReason, UserChannelId, UserSpliceId,
        };

        use crate::kv::{SpliceInRecord, SpliceInRecordState, signed};

        let kv = KvStore::in_memory();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let handle = runtime.handle();
        let lsp: tender_ldk_engine::bitcoin::secp256k1::PublicKey =
            "02eec7245d6b7d2ccb30380bfbe2a3648cd7a942653f5aa340edcea1f283686619"
                .parse()
                .unwrap();

        let [signed_id, failed_id, locked_id, corrupt_id] = [1, 2, 3, 4].map(UserSpliceId);
        let (signed_txid, locked_txid) = (
            Txid::from_byte_array([0x11; 32]),
            Txid::from_byte_array([0x33; 32]),
        );
        let record = |id, state| SpliceInRecord {
            user_splice_id: id,
            rate: FeeRate::from_sat_per_kwu(2500),
            contribution: None,
            state,
        };
        handle.block_on(async {
            for r in [
                record(signed_id, SpliceInRecordState::Negotiating),
                record(failed_id, SpliceInRecordState::Negotiating),
                record(locked_id, signed(locked_txid)),
            ] {
                kv.write_splice_in(&r).await.unwrap();
            }
            kv.write(
                kv::PRIMARY,
                kv::SPLICE_INS_SECONDARY,
                &kv::user_splice_id_key(corrupt_id),
                vec![kv::SPLICE_IN_RECORD_VERSION + 1, 0],
            )
            .await
            .unwrap();
        });

        let (cid, ucid) = (ChannelId([1; 32]), UserChannelId(1));
        let failed = |id, reason| Event::SpliceNegotiationFailed {
            channel_id: cid,
            user_channel_id: ucid,
            counterparty_node_id: lsp,
            reason: Some(reason),
            parameters: None,
            user_splice_id: Some(id),
        };
        let acks = replay_queue(
            &kv,
            &[],
            handle,
            vec![
                Event::SpliceNegotiated {
                    channel_id: cid,
                    user_channel_id: ucid,
                    counterparty_node_id: lsp,
                    new_funding_txo: OutPoint::new(signed_txid, 0),
                    user_splice_id: Some(signed_id),
                },
                failed(failed_id, SpliceFailureReason::PeerDisconnected),
                Event::ChannelReady {
                    channel_id: cid,
                    user_channel_id: ucid,
                    counterparty_node_id: Some(lsp),
                    funding_txo: Some(OutPoint::new(locked_txid, 0)),
                },
                Event::SpliceDiscarded {
                    channel_id: cid,
                    txid: Some(signed_txid),
                    reason: SpliceDiscardReason::ChannelClosed,
                    user_splice_id: Some(signed_id),
                },
                failed(corrupt_id, SpliceFailureReason::Unknown),
            ],
        );
        assert_eq!(acks, 5);
        assert_eq!(handle.block_on(kv.read_splice_in(signed_id)).unwrap(), None);
        assert_eq!(handle.block_on(kv.read_splice_in(failed_id)).unwrap(), None);
        assert_eq!(handle.block_on(kv.read_splice_in(locked_id)).unwrap(), None);
        assert_eq!(
            handle
                .block_on(kv.read_optional(
                    kv::PRIMARY,
                    kv::SPLICE_INS_SECONDARY,
                    &kv::user_splice_id_key(corrupt_id),
                ))
                .unwrap(),
            Some(vec![kv::SPLICE_IN_RECORD_VERSION + 1, 0])
        );
    }

    fn unspent_output(txid: Txid, vout: u32, confirmed: bool, is_internal: bool) -> UnspentOutput {
        use tender_ldk_engine::bitcoin::hashes::Hash as _;
        use tender_ldk_engine::bitcoin::{BlockHash, OutPoint};

        UnspentOutput {
            outpoint: OutPoint::new(txid, vout),
            value_sats: 50_000,
            confirmation_status: if confirmed {
                ConfirmationStatus::Confirmed {
                    block_hash: BlockHash::from_byte_array([0xaa; 32]),
                    height: 100,
                    timestamp: 1_700_000_000,
                }
            } else {
                ConfirmationStatus::Unconfirmed
            },
            is_locked: false,
            is_internal,
        }
    }

    fn inbound_deposit(txid: Txid) -> OnchainSyncedTx {
        OnchainSyncedTx {
            txid,
            direction: PaymentDirection::Inbound,
            tx_type: None,
            payment_id: None,
        }
    }

    #[test]
    fn onchain_received_emits_when_a_deposit_is_first_seen_or_confirms() {
        use tender_ldk_engine::bitcoin::hashes::Hash as _;

        let tx_a = Txid::from_byte_array([0x11; 32]);
        let tx_b = Txid::from_byte_array([0x22; 32]);
        let splice_tx = Txid::from_byte_array([0x33; 32]);

        let mut seen = seed_seen_deposits(&[]);
        let unconfirmed = [unspent_output(tx_a, 0, false, false)];
        assert_eq!(
            detect_onchain_received(&mut seen, &[inbound_deposit(tx_a)], &unconfirmed),
            vec![(tx_a, DepositConfirmation::Unconfirmed)]
        );
        assert_eq!(
            detect_onchain_received(&mut seen, &[inbound_deposit(tx_a)], &unconfirmed),
            vec![]
        );
        let confirmed = [unspent_output(tx_a, 0, true, false)];
        assert_eq!(
            detect_onchain_received(&mut seen, &[inbound_deposit(tx_a)], &confirmed),
            vec![(tx_a, DepositConfirmation::Confirmed)]
        );
        assert_eq!(
            detect_onchain_received(&mut seen, &[inbound_deposit(tx_a)], &confirmed),
            vec![]
        );
        assert_eq!(
            detect_onchain_received(&mut seen, &[inbound_deposit(tx_a)], &unconfirmed),
            vec![]
        );
        assert_eq!(
            detect_onchain_received(&mut seen, &[inbound_deposit(tx_a)], &confirmed),
            vec![(tx_a, DepositConfirmation::Confirmed)]
        );
        let with_b = [
            unspent_output(tx_a, 0, true, false),
            unspent_output(tx_b, 0, true, false),
        ];
        assert_eq!(
            detect_onchain_received(
                &mut seen,
                &[
                    inbound_deposit(splice_tx),
                    inbound_deposit(tx_b),
                    inbound_deposit(tx_b),
                ],
                &with_b,
            ),
            vec![(tx_b, DepositConfirmation::Confirmed)]
        );
        assert_eq!(
            detect_onchain_received(&mut seen, &[inbound_deposit(splice_tx)], &[]),
            vec![]
        );
        assert!(seen.is_empty());
    }

    #[test]
    fn onchain_received_excludes_change_closes_claims_and_sweeps() {
        use tender_ldk_engine::bitcoin::hashes::Hash as _;
        use tender_ldk_engine::bitcoin::secp256k1::PublicKey;
        use tender_ldk_engine::lightning::ln::types::ChannelId;
        use tender_ldk_engine::payment::TransactionType;

        let counterparty =
            PublicKey::from_slice(&[2_u8; 33]).expect("valid compressed test pubkey");
        let channel_id = ChannelId([0xaa; 32]);
        let deposit_tx = Txid::from_byte_array([0x60; 32]);
        let change_tx = Txid::from_byte_array([0x61; 32]);
        let unlabeled_sweep_tx = Txid::from_byte_array([0x62; 32]);
        let self_send_tx = Txid::from_byte_array([0x63; 32]);
        let coop_close_tx = Txid::from_byte_array([0x64; 32]);
        let claim_tx = Txid::from_byte_array([0x65; 32]);
        let sweep_tx = Txid::from_byte_array([0x66; 32]);

        let unspent = [
            unspent_output(deposit_tx, 0, false, false),
            unspent_output(change_tx, 1, false, true),
            unspent_output(unlabeled_sweep_tx, 0, true, true),
            unspent_output(self_send_tx, 0, true, false),
            unspent_output(coop_close_tx, 0, true, false),
            unspent_output(claim_tx, 0, true, false),
            unspent_output(sweep_tx, 0, true, true),
        ];
        let synced = [
            inbound_deposit(deposit_tx),
            OnchainSyncedTx {
                txid: change_tx,
                direction: PaymentDirection::Outbound,
                tx_type: None,
                payment_id: None,
            },
            inbound_deposit(unlabeled_sweep_tx),
            OnchainSyncedTx {
                txid: self_send_tx,
                direction: PaymentDirection::Outbound,
                tx_type: None,
                payment_id: None,
            },
            OnchainSyncedTx {
                txid: coop_close_tx,
                direction: PaymentDirection::Inbound,
                tx_type: Some(TransactionType::CooperativeClose {
                    counterparty_node_id: counterparty,
                    channel_id,
                }),
                payment_id: None,
            },
            OnchainSyncedTx {
                txid: claim_tx,
                direction: PaymentDirection::Inbound,
                tx_type: Some(TransactionType::Claim {
                    counterparty_node_id: counterparty,
                    channel_id,
                }),
                payment_id: None,
            },
            OnchainSyncedTx {
                txid: sweep_tx,
                direction: PaymentDirection::Inbound,
                tx_type: Some(TransactionType::Sweep {
                    channels: Vec::new(),
                }),
                payment_id: None,
            },
        ];

        let mut seen = seed_seen_deposits(&[]);
        assert_eq!(
            detect_onchain_received(&mut seen, &synced, &unspent),
            vec![(deposit_tx, DepositConfirmation::Unconfirmed)]
        );
    }

    #[test]
    fn startup_seeded_deposits_do_not_reemit_until_they_confirm() {
        use tender_ldk_engine::bitcoin::hashes::Hash as _;

        let already_confirmed = Txid::from_byte_array([0x44; 32]);
        let was_unconfirmed = Txid::from_byte_array([0x55; 32]);

        let initial = [
            unspent_output(already_confirmed, 0, true, false),
            unspent_output(was_unconfirmed, 0, false, false),
        ];
        let mut seen = seed_seen_deposits(&initial);

        assert_eq!(
            detect_onchain_received(
                &mut seen,
                &[
                    inbound_deposit(already_confirmed),
                    inbound_deposit(was_unconfirmed),
                ],
                &initial,
            ),
            vec![]
        );
        let after_block = [
            unspent_output(already_confirmed, 0, true, false),
            unspent_output(was_unconfirmed, 0, true, false),
        ];
        assert_eq!(
            detect_onchain_received(
                &mut seen,
                &[
                    inbound_deposit(already_confirmed),
                    inbound_deposit(was_unconfirmed),
                ],
                &after_block,
            ),
            vec![(was_unconfirmed, DepositConfirmation::Confirmed)]
        );
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "verifies pre-ack IO stop for replay and live loop plus post-ack pruning order"
    )]
    fn activity_kv_io_error_stops_replay_and_live_loop_before_ack_and_pruning_runs_after_ack() {
        use tender_core::activity::{ActivityEntry, ActivityKind, PRUNE_BATCH};
        use tender_ldk_engine::lightning::util::persist::PaginatedKVStoreSyncWrapper;

        struct FailActivityOnly {
            memory: Arc<Memory>,
            fail: Arc<AtomicBool>,
        }

        impl KVStoreSync for FailActivityOnly {
            fn read(&self, primary: &str, secondary: &str, key: &str) -> io::Result<Vec<u8>> {
                self.memory.read(primary, secondary, key)
            }

            fn write(
                &self,
                primary: &str,
                secondary: &str,
                key: &str,
                buf: Vec<u8>,
            ) -> io::Result<()> {
                if secondary == kv::ACTIVITY_SECONDARY && self.fail.load(Ordering::SeqCst) {
                    return Err(io::Error::new(
                        io::ErrorKind::Other,
                        "activity write failed",
                    ));
                }
                self.memory.write(primary, secondary, key, buf)
            }

            fn remove(
                &self,
                primary: &str,
                secondary: &str,
                key: &str,
                lazy: bool,
            ) -> io::Result<()> {
                self.memory.remove(primary, secondary, key, lazy)
            }

            fn list(&self, primary: &str, secondary: &str) -> io::Result<Vec<String>> {
                self.memory.list(primary, secondary)
            }
        }

        impl PaginatedKVStoreSync for FailActivityOnly {
            fn list_paginated(
                &self,
                primary: &str,
                secondary: &str,
                page_token: Option<PageToken>,
            ) -> io::Result<PaginatedListResponse> {
                self.memory.list_paginated(primary, secondary, page_token)
            }
        }

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let handle = runtime.handle();
        let fail = Arc::new(AtomicBool::new(true));
        let memory = Arc::new(Memory::default());
        let kv = KvStore::from_store(PaginatedKVStoreSyncWrapper(Arc::new(FailActivityOnly {
            memory: Arc::clone(&memory),
            fail: Arc::clone(&fail),
        })));
        let activity = ActivityStore::new(kv.clone());
        let recv = Event::PaymentReceived {
            payment_id: PaymentId([0xaa; 32]),
            payment_hash: PaymentHash([0xbb; 32]),
            amount_msat: 5_000,
            custom_records: Vec::new(),
            claim_id: None,
            counterparty_skimmed_fee_msat: None,
        };

        let replay_acked = std::cell::Cell::new(false);
        let replay_err = replay_queued_events_with(
            &kv,
            &activity,
            &[],
            handle,
            &NoopSource,
            || Some(recv.clone()),
            || {
                replay_acked.set(true);
                Ok(())
            },
            legacy,
            no_splices,
        )
        .unwrap_err();
        assert!(!replay_acked.get());
        assert!(matches!(
            replay_err,
            RepairError::Activity(ActivityStoreError::Kv(KvError::Io { .. }))
        ));

        let mut builder =
            tender_ldk_engine::Builder::from_config(tender_ldk_engine::config::Config {
                network: tender_ldk_engine::bitcoin::Network::Regtest,
                ..tender_ldk_engine::config::Config::default()
            });
        builder.set_log_facade_logger();
        builder.set_chain_source_esplora("http://127.0.0.1:1".to_string(), None);
        let node = Arc::new(
            builder
                .build_with_store(
                    crate::Mnemonic::from_entropy(&[8; 16]).unwrap().entropy(),
                    PaginatedKVStoreSyncWrapper(Arc::new(Memory::default())),
                )
                .unwrap(),
        );
        let config = SpliceInConfig {
            lsp: usable_channel().counterparty.node_id,
            max_splice_in_fee_rate: MaxSpliceInFeeRate::default(),
            max_splice_in_fee_share: MaxSpliceInFeeShare::default(),
        };
        let mut state = LoopState {
            activity: activity.clone(),
            deadlines: Deadlines::default(),
            driver: Driver::new(config, SpliceSlot::default()),
            hand_offs: HandOffs::new(crate::StuckSendAfter::default()),
            index_scan: IndexScanTask::default(),
            max_activity_entries: MaxActivityEntries::new(PRUNE_BATCH).unwrap(),
            pending_reconcile_candidate: None,
            queued_onchain_send_events: kv.onchain_sends.attach_events(),
            seen_deposits: HashMap::new(),
            splice_in_config: config,
            wallet_started_at_secs: 0,
        };
        let (sender, _) = broadcast::channel(BACKLOG);

        let live_err = handle
            .block_on(on_event(
                &node,
                &kv,
                &mut state,
                &sender,
                &recv,
                async || panic!("acknowledged though activity write failed"),
            ))
            .unwrap_err();
        assert!(matches!(
            live_err,
            Unhandled::Activity(ActivityStoreError::Kv(KvError::Io { .. }))
        ));

        fail.store(false, Ordering::SeqCst);
        handle.block_on(async {
            activity.spawn_index_scan(handle).await.unwrap().unwrap();
            for i in 0..u8::try_from(PRUNE_BATCH).unwrap() {
                let mut pid = [0_u8; 32];
                pid[0] = i;
                activity
                    .upsert_entry(ActivityEntry {
                        created_at_secs: u64::from(i) + 1,
                        finalized: true,
                        kind: ActivityKind::LnReceive {
                            amount: Msat(1_000),
                            fee: Msat(0),
                            payment_hash: PaymentHash(pid),
                            payment_id: PaymentId(pid),
                        },
                    })
                    .await
                    .unwrap();
            }
        });

        let ack_saw_checkpoint = std::cell::Cell::new(None);
        handle
            .block_on(on_event(
                &node,
                &kv,
                &mut state,
                &sender,
                &recv,
                async || {
                    let err = memory
                        .read(
                            kv::PRIMARY,
                            kv::ACTIVITY_META_SECONDARY,
                            kv::ACTIVITY_CHECKPOINT_KEY,
                        )
                        .unwrap_err();
                    ack_saw_checkpoint.set(Some(err.kind()));
                    Ok(())
                },
            ))
            .unwrap();
        assert_eq!(ack_saw_checkpoint.get(), Some(io::ErrorKind::NotFound));
        let meta_after = handle.block_on(activity.read_meta()).unwrap();
        assert_eq!(meta_after.checkpoint_count, PRUNE_BATCH as u64);
    }

    fn channel_closed_event(
        channel_id: ChannelId,
        reason: tender_ldk_engine::lightning::events::ClosureReason,
        last_local_balance_msat: u64,
    ) -> Event {
        Event::ChannelClosed {
            channel_id,
            user_channel_id: UserChannelId(1),
            counterparty_node_id:
                "02eec7245d6b7d2ccb30380bfbe2a3648cd7a942653f5aa340edcea1f283686619"
                    .parse()
                    .unwrap(),
            reason: Some(reason),
            last_local_balance_msat: Some(last_local_balance_msat),
            channel_funding_txo: Some(OutPoint::new(Txid::from_byte_array(channel_id.0), 0)),
        }
    }

    #[test]
    fn channel_closed_persists_before_ack_and_emits_matching_type_after_ack() {
        use tender_core::activity::{ActivityId, ActivityKind};
        use tender_ldk_engine::lightning::events::ClosureReason;

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let handle = runtime.handle();
        let kv = KvStore::in_memory();
        let node = offline_node();
        let mut state = loop_state(&kv);
        let (sender, mut receiver) = broadcast::channel(BACKLOG);

        let err_ch = ChannelId([0x41; 32]);
        let err_close = channel_closed_event(
            err_ch,
            ClosureReason::ProcessingError {
                err: String::from("closing_signed stalled"),
            },
            50_000_000,
        );
        assert_eq!(translate(&err_close), None);

        let activity_for_ack = state.activity.clone();
        let mut acknowledged = false;
        handle
            .block_on(on_event(
                &node,
                &kv,
                &mut state,
                &sender,
                &err_close,
                async || {
                    assert_eq!(
                        receiver.try_recv(),
                        Err(broadcast::error::TryRecvError::Empty)
                    );
                    let stored = activity_for_ack
                        .read_entry(ActivityId::ChannelClose(err_ch))
                        .await
                        .unwrap()
                        .unwrap();
                    assert!(matches!(
                        stored.kind,
                        ActivityKind::ChannelClose {
                            closing_type: ClosingType::LocalForce,
                            ..
                        }
                    ));
                    acknowledged = true;
                    Ok(())
                },
            ))
            .unwrap();
        assert!(acknowledged);
        assert_eq!(
            receiver.try_recv(),
            Ok(WalletEvent::ChannelClosed {
                channel_id: err_ch,
                closing_type: ClosingType::LocalForce,
            })
        );
    }

    #[test]
    fn channel_closed_emits_nothing_when_ack_fails_and_emits_on_retry() {
        use tender_ldk_engine::lightning::events::ClosureReason;

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let handle = runtime.handle();
        let kv = KvStore::in_memory();
        let node = offline_node();
        let mut state = loop_state(&kv);
        let (sender, mut receiver) = broadcast::channel(BACKLOG);

        let coop_ch = ChannelId([0x42; 32]);
        let coop_close = channel_closed_event(
            coop_ch,
            ClosureReason::LocallyInitiatedCooperativeClosure,
            60_000_000,
        );
        let failed = handle.block_on(on_event(
            &node,
            &kv,
            &mut state,
            &sender,
            &coop_close,
            async || Err(NodeError::PersistenceFailed),
        ));
        assert!(matches!(
            failed,
            Err(Unhandled::EventHandled(NodeError::PersistenceFailed))
        ));
        assert_eq!(
            receiver.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        );

        handle
            .block_on(on_event(
                &node,
                &kv,
                &mut state,
                &sender,
                &coop_close,
                async || {
                    assert_eq!(
                        receiver.try_recv(),
                        Err(broadcast::error::TryRecvError::Empty)
                    );
                    Ok(())
                },
            ))
            .unwrap();
        assert_eq!(
            receiver.try_recv(),
            Ok(WalletEvent::ChannelClosed {
                channel_id: coop_ch,
                closing_type: ClosingType::Cooperative {
                    channel_balance: Some(Msat(60_000_000)),
                },
            })
        );
    }
}
