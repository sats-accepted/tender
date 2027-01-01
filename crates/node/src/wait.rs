//! Spec 01, The API: direct `EventSink` Phase 1 delivery before engine commits, paired with a
//! serialized Phase 2 post-commit worker that translates node events into wallet events and
//! broadcasts them to every subscriber. Phase 1 persists wallet state (such as failure reasons and
//! unfinalized receive rows) before the engine commits; Phase 2 runs post-commit work (including
//! finalizing receives, settling open on-chain sends, and driving invoice expiry) once each
//! producer releases its `EventCommit`.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};
use std::time::{Duration, SystemTime, SystemTimeError, UNIX_EPOCH};

use tender_core::activity::{
    ActivityId, ClosingType, MaxActivityEntries, PendingCandidate, UserSpliceId,
};
use tender_core::amount::{Msat, NotMsat};
use tender_core::error::ErrorKind;
use tender_core::invoice::Deadlines;
use tender_core::splice_in::HeldPart;
use tender_ldk_engine::bitcoin::secp256k1::PublicKey;
use tender_ldk_engine::bitcoin::{OutPoint, Txid};
use tender_ldk_engine::lightning::ln::channelmanager::PaymentId;
use tender_ldk_engine::lightning::ln::types::ChannelId;
use tender_ldk_engine::lightning_types::payment::PaymentHash;
use tender_ldk_engine::payment::{
    ConfirmationStatus, FailureProvenance, PaymentDirection, UnspentOutput,
};
use tender_ldk_engine::{
    ChannelDetails, Event, EventCommit, EventDelivery, EventSink, EventSinkError, Node, NodeError,
    OnchainOperationId, OnchainSyncedTx, PaymentReceiveFailureReason, SpliceDiscardReason,
    UserSpliceId as LdkUserSpliceId,
};
use tokio::runtime::Handle;
use tokio::sync::broadcast::error::RecvError;
#[cfg(test)]
use tokio::sync::watch;
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::task::{JoinError, JoinHandle};

use crate::Wallet;
use crate::activity::{self, ActivityEventOutcome, ActivityHookError, ActivitySource};
use crate::activity_store::{ActivityStore, ActivityStoreError, IndexScanTask};
use crate::balance;
use crate::hand_off::HandOffs;
use crate::invoices::{
    self, BatchLookupError, Change, ExpireBatchError, ExpiryOutcome, RecordError, RepairError,
};
use crate::kv::{self, KvError, KvOperation, KvStore};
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
const PHASE2_RETRY_BASE: Duration = Duration::from_millis(250);
const PHASE2_RETRY_CAP: Duration = Duration::from_secs(2);
pub(crate) const PHASE2_STOP_WAIT: Duration = Duration::from_secs(10);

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

/// An event-pipeline error in Phase 1 or Phase 2: transient errors retry with backoff, whereas a
/// permanent error closes event subscribers (`EventsEnded` / HTTP 503) while Phase 2 stays alive.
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
    #[error(
        "telling whether {} expired (failed on invoice {failed})",
        format_invoices(payment_hashes)
    )]
    Expiry {
        failed: PaymentHash,
        payment_hashes: Vec<PaymentHash>,
        #[source]
        source: Box<RecordError>,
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
pub(crate) enum End {
    Failed(Arc<Unhandled>),
    /// It was told to.
    Stopped,
}

/// Shared slot holding the sole Phase 2 work sender; taking it closes the channel immediately even
/// if engine producers still hold unreleased `EventCommit` closures.
pub(crate) type Phase2TxSlot = Arc<Mutex<Option<mpsc::UnboundedSender<PostEventWork>>>>;
/// Shared slot holding the sole subscriber broadcast sender so permanent errors can close
/// subscribers (`EventsEnded` / HTTP 503) independently while Phase 2 stays alive.
pub(crate) type SubscriberTxSlot = Arc<Mutex<Option<broadcast::Sender<WalletEvent>>>>;

fn end_subscribers(end: &OnceLock<End>, subscriber_tx: &SubscriberTxSlot, reason: End) {
    // Set `end` before closing `subscriber_tx` so `events_ended()` always sees the recorded cause.
    let _ = end.set(reason);
    let _ = subscriber_tx
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
}

fn broadcast_event(subscriber_tx: &SubscriberTxSlot, event: WalletEvent) {
    let guard = subscriber_tx.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(sender) = guard.as_ref() {
        let _ = sender.send(event);
    }
}

fn send_phase2(slot: &Phase2TxSlot, work: PostEventWork) {
    let guard = slot.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(sender) = guard.as_ref() {
        let _ = sender.send(work);
    }
}

pub(crate) fn close_phase2_slot(slot: &Phase2TxSlot) {
    let _ = slot.lock().unwrap_or_else(PoisonError::into_inner).take();
}

const fn is_transient_kv(err: &KvError) -> bool {
    match err {
        KvError::Io { .. } => true,
        KvError::CorruptRecord { .. }
        | KvError::NewerMigration { .. }
        | KvError::NewerSchema { .. }
        | KvError::OrphanData { .. }
        | KvError::TenderNamespaceMissing { .. }
        | KvError::UnexpectedMigration { .. }
        | KvError::WrongNetwork { .. } => false,
    }
}

fn is_transient_join(err: &JoinError) -> bool {
    err.is_cancelled()
}

fn is_transient_activity_store(err: &ActivityStoreError) -> bool {
    match err {
        ActivityStoreError::Arithmetic(_)
        | ActivityStoreError::CorruptEntry { .. }
        | ActivityStoreError::CorruptMeta(_)
        | ActivityStoreError::InvalidEntry { .. } => false,
        ActivityStoreError::Kv(kv) => is_transient_kv(kv),
        ActivityStoreError::ScanTask(join) => is_transient_join(join),
    }
}

const fn is_transient_node(err: &NodeError) -> bool {
    !matches!(
        err,
        NodeError::CorruptPaymentRecord | NodeError::CorruptPreparedOnchainTx
    )
}

fn is_transient_record_error(err: &RecordError) -> bool {
    match err {
        RecordError::Kv(kv) => is_transient_kv(kv),
        RecordError::Payments(node) | RecordError::Send(node) => is_transient_node(node),
        RecordError::SendUnfinished(join) => is_transient_join(join),
    }
}

fn is_transient_settle(err: &SettleError) -> bool {
    match err {
        SettleError::Activity { source, .. } => is_transient_activity_store(source),
        SettleError::Ask { source, .. } => is_transient_join(source),
        SettleError::Broadcast { source, .. } | SettleError::Prepared { source, .. } => {
            is_transient_node(source)
        }
        SettleError::CorruptPrepared { .. } => false,
        SettleError::Kv(kv) => is_transient_kv(kv),
    }
}

fn is_transient_splice_in(err: &SpliceInError) -> bool {
    match err {
        SpliceInError::Activity { source, .. } => is_transient_activity_store(source),
        SpliceInError::Clock(_) | SpliceInError::DuplicateSpliceId { .. } => false,
        SpliceInError::Entropy(_) => true,
        SpliceInError::Kv(kv) => is_transient_kv(kv),
        SpliceInError::ListChannels { source, .. }
        | SpliceInError::ReconcileSigned { source, .. }
        | SpliceInError::Snapshot { source, .. }
        | SpliceInError::SpliceIn { source, .. } => is_transient_join(source),
        SpliceInError::SettleOnchainSends(err) => is_transient_settle(err),
    }
}

fn is_transient_unhandled(err: &Unhandled) -> bool {
    match err {
        Unhandled::Activity(err) => is_transient_activity_store(err),
        Unhandled::ActivityNode(err) | Unhandled::EventHandled(err) => is_transient_node(err),
        Unhandled::ActivityUnfinished(join)
        | Unhandled::ExpiryUnfinished { source: join, .. }
        | Unhandled::ListUnspent(join)
        | Unhandled::LoopUnfinished(join) => is_transient_join(join),
        Unhandled::Clock(_) | Unhandled::LoopDropped => false,
        Unhandled::Expiry { source, .. } => is_transient_record_error(source),
        Unhandled::OnchainSend(err) => is_transient_settle(err),
        Unhandled::Record { source, .. } => is_transient_record_error(source),
        Unhandled::SpliceIn(err) => is_transient_splice_in(err),
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
enum Phase1RetryKey {
    ChannelClosed {
        channel_id: ChannelId,
    },
    ChannelReady {
        channel_id: ChannelId,
        funding_txo: Option<OutPoint>,
    },
    SpliceDiscarded {
        channel_id: ChannelId,
        reason: SpliceDiscardReason,
        txid: Option<Txid>,
        user_splice_id: Option<LdkUserSpliceId>,
    },
    SpliceNegotiated {
        channel_id: ChannelId,
        txid: Txid,
        user_splice_id: Option<LdkUserSpliceId>,
    },
    SpliceNegotiationFailed {
        channel_id: ChannelId,
        user_splice_id: Option<LdkUserSpliceId>,
    },
    WalletSync,
}

fn phase1_retry_key(event: &Event) -> Option<Phase1RetryKey> {
    match event {
        Event::ChannelClosed { channel_id, .. } => Some(Phase1RetryKey::ChannelClosed {
            channel_id: *channel_id,
        }),
        Event::ChannelReady {
            channel_id,
            funding_txo,
            ..
        } => Some(Phase1RetryKey::ChannelReady {
            channel_id: *channel_id,
            funding_txo: *funding_txo,
        }),
        Event::OnchainWalletSynced { .. } => Some(Phase1RetryKey::WalletSync),
        Event::SpliceDiscarded {
            channel_id,
            reason,
            txid,
            user_splice_id,
        } => Some(Phase1RetryKey::SpliceDiscarded {
            channel_id: *channel_id,
            reason: *reason,
            txid: *txid,
            user_splice_id: *user_splice_id,
        }),
        Event::SpliceNegotiated {
            channel_id,
            new_funding_txo,
            user_splice_id,
            ..
        } => Some(Phase1RetryKey::SpliceNegotiated {
            channel_id: *channel_id,
            txid: new_funding_txo.txid,
            user_splice_id: *user_splice_id,
        }),
        Event::SpliceNegotiationFailed {
            channel_id,
            user_splice_id,
            ..
        } => Some(Phase1RetryKey::SpliceNegotiationFailed {
            channel_id: *channel_id,
            user_splice_id: *user_splice_id,
        }),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PostEventItem {
    BroadcastPrepared {
        id: OnchainSendId,
        op_id: OnchainOperationId,
    },
    WalletEvent(WalletEvent),
}

fn merge_dedup(retained: Vec<PostEventItem>, current: Vec<PostEventItem>) -> Vec<PostEventItem> {
    let mut merged = Vec::with_capacity(retained.len() + current.len());
    for item in retained.into_iter().chain(current) {
        if !merged.contains(&item) {
            merged.push(item);
        }
    }
    merged
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PostEventActivityStep {
    CheckpointAndReconcile,
    CheckpointOnly,
    None,
}

#[derive(Default)]
struct PendingPhase1Retry {
    ambiguous_splice_events: Vec<(LdkUserSpliceId, SpliceInEvent)>,
    items: Vec<PostEventItem>,
}

pub(crate) struct PostEventCommit {
    activity_step: PostEventActivityStep,
    finalize_ln_receive: Option<PaymentId>,
    finalize_onchain_entries: Vec<ActivityId>,
    items: Vec<PostEventItem>,
    onchain_synced_txs: Option<Vec<OnchainSyncedTx>>,
    remove_deadline: Option<PaymentHash>,
    run_splice_in_drive: bool,
    settle_open_sends: bool,
}

pub(crate) enum PostEventWork {
    Commit(PostEventCommit),
    Drain(oneshot::Sender<()>),
    SpliceWatchChanged,
}

/// Handles created before `Node::start()` so `NodeEventSink` can enqueue commits from initial
/// wallet syncs before `Events::start()` spawns the Phase 2 worker.
pub(crate) struct EventChannels {
    pub(crate) end: Arc<OnceLock<End>>,
    pub(crate) phase2_rx: mpsc::UnboundedReceiver<PostEventWork>,
    pub(crate) phase2_tx_slot: Phase2TxSlot,
    pub(crate) splice_watch_pending: Arc<AtomicBool>,
    pub(crate) subscriber_tx_slot: SubscriberTxSlot,
    pub(crate) template: broadcast::Receiver<WalletEvent>,
}

impl EventChannels {
    pub(crate) fn new() -> Self {
        let (phase2_tx, phase2_rx) = mpsc::unbounded_channel();
        let (subscriber_tx, template) = broadcast::channel(BACKLOG);
        Self {
            end: Arc::new(OnceLock::new()),
            phase2_rx,
            phase2_tx_slot: Arc::new(Mutex::new(Some(phase2_tx))),
            splice_watch_pending: Arc::new(AtomicBool::new(false)),
            subscriber_tx_slot: Arc::new(Mutex::new(Some(subscriber_tx))),
            template,
        }
    }
}

/// Direct `EventSink` registered on `Node` before `Node::start()`. Holds `Weak<Node>` to avoid
/// an `Arc<Node>` cycle and captures only `Phase2TxSlot` inside `EventCommit` closures.
pub(crate) struct NodeEventSink {
    activity: ActivityStore,
    end: Arc<OnceLock<End>>,
    kv: KvStore,
    lsp: PublicKey,
    node: Weak<Node>,
    pending_retries: Mutex<HashMap<Phase1RetryKey, PendingPhase1Retry>>,
    phase2_tx_slot: Phase2TxSlot,
    splice_watch_pending: Arc<AtomicBool>,
    subscriber_tx_slot: SubscriberTxSlot,
}

impl NodeEventSink {
    #[expect(
        clippy::too_many_arguments,
        reason = "wires pre-start shared slots, stores, and weak node handle into the sink"
    )]
    pub(crate) fn new(
        node: Weak<Node>,
        kv: KvStore,
        activity: ActivityStore,
        lsp: PublicKey,
        phase2_tx_slot: Phase2TxSlot,
        subscriber_tx_slot: SubscriberTxSlot,
        end: Arc<OnceLock<End>>,
        splice_watch_pending: Arc<AtomicBool>,
    ) -> Arc<Self> {
        Arc::new(Self {
            activity,
            end,
            kv,
            lsp,
            node,
            pending_retries: Mutex::new(HashMap::new()),
            phase2_tx_slot,
            splice_watch_pending,
            subscriber_tx_slot,
        })
    }

    async fn handle_pre_start(&self, node: &Arc<Node>, event: &Event) -> Result<(), Unhandled> {
        if let Some(wallet_event) = translate(event) {
            record(node, &self.kv, wallet_event).await?;
        }
        let _ = activity::handle_node_event(
            node,
            &self.kv,
            &self.activity,
            event,
            activity::unix_now_secs(),
        )
        .await
        .map_err(|err| match err {
            ActivityHookError::Node(source) => Unhandled::ActivityNode(source),
            ActivityHookError::Store(source) => Unhandled::Activity(source),
        })?;
        let channels = node.list_channels();
        onchain_sends::replay_event_async(node, &self.kv, &self.activity, event)
            .await
            .map_err(Unhandled::OnchainSend)?;
        splice_in::replay_event(&self.kv, &self.activity, &channels, event)
            .await
            .map_err(|err| Unhandled::SpliceIn(SpliceInError::from(err)))?;
        Ok(())
    }

    async fn handle_live(
        &self,
        node: &Arc<Node>,
        event: &Event,
    ) -> Result<EventCommit, EventSinkError> {
        self.handle_live_with(
            node,
            event,
            |node, kv, activity, event, now_secs| async move {
                activity::handle_node_event(node, kv, activity, event, now_secs).await
            },
        )
        .await
    }

    #[expect(
        clippy::too_many_lines,
        reason = "runs Phase 1 durable handlers, per-event retry merging, and permanent error handling together"
    )]
    async fn handle_live_with<'a, F, Fut>(
        &'a self,
        node: &'a Arc<Node>,
        event: &'a Event,
        run_activity: F,
    ) -> Result<EventCommit, EventSinkError>
    where
        F: FnOnce(&'a Arc<Node>, &'a KvStore, &'a ActivityStore, &'a Event, u64) -> Fut,
        Fut: Future<Output = Result<ActivityEventOutcome, ActivityHookError>> + 'a,
    {
        let retry_key = phase1_retry_key(event);
        let mut ambiguous_splice_events = retry_key
            .as_ref()
            .and_then(|key| {
                self.pending_retries
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .get(key)
                    .map(|pending| pending.ambiguous_splice_events.clone())
            })
            .unwrap_or_default();
        let mut local_items = Vec::new();
        let mut onchain_events = Vec::new();
        let mut broadcasts = Vec::new();
        let mut splice_events = Vec::new();

        let step_result: Result<
            (ActivityEventOutcome, onchain_sends::Phase1OnchainOutcome),
            Unhandled,
        > = async {
            if let Some(wallet_event) = translate(event) {
                record(node, &self.kv, wallet_event).await?;
                local_items.push(PostEventItem::WalletEvent(wallet_event));
            }
            let activity_outcome = run_activity(
                node,
                &self.kv,
                &self.activity,
                event,
                activity::unix_now_secs(),
            )
            .await
            .map_err(|err| match err {
                ActivityHookError::Node(source) => Unhandled::ActivityNode(source),
                ActivityHookError::Store(source) => Unhandled::Activity(source),
            })?;
            if let (Event::ChannelClosed { channel_id, .. }, Some(closing_type)) =
                (event, activity_outcome.closing_type)
            {
                local_items.push(PostEventItem::WalletEvent(WalletEvent::ChannelClosed {
                    channel_id: *channel_id,
                    closing_type,
                }));
            }
            let onchain_outcome = onchain_sends::handle_event_phase1(
                node,
                &self.kv,
                &self.activity,
                event,
                &mut onchain_events,
                &mut broadcasts,
            )
            .await
            .map_err(Unhandled::OnchainSend)?;
            splice_in::handle_event_phase1(
                node,
                &self.kv,
                &self.activity,
                self.lsp,
                event,
                &mut splice_events,
                &mut ambiguous_splice_events,
            )
            .await
            .map_err(Unhandled::SpliceIn)?;
            Ok((activity_outcome, onchain_outcome))
        }
        .await;

        for splice_event in splice_events {
            local_items.push(PostEventItem::WalletEvent(WalletEvent::from(splice_event)));
        }
        for send_event in onchain_events {
            local_items.push(PostEventItem::WalletEvent(WalletEvent::from(send_event)));
        }
        for (id, op_id) in broadcasts {
            local_items.push(PostEventItem::BroadcastPrepared { id, op_id });
        }

        match step_result {
            Ok((activity_outcome, onchain_outcome)) => {
                let retained = retry_key
                    .as_ref()
                    .and_then(|key| {
                        self.pending_retries
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .remove(key)
                    })
                    .map(|pending| pending.items)
                    .unwrap_or_default();
                let merged_items = merge_dedup(retained, local_items);
                let (finalize_ln_receive, remove_deadline) = match event {
                    Event::PaymentReceived {
                        payment_id,
                        payment_hash,
                        claim_id,
                        ..
                    } => (Some(claim_id.unwrap_or(*payment_id)), Some(*payment_hash)),
                    _ => (None, None),
                };
                let onchain_synced_txs = match event {
                    Event::OnchainWalletSynced { txs, .. } if !txs.is_empty() => Some(txs.clone()),
                    _ => None,
                };
                let settle_open_sends = matches!(
                    event,
                    Event::ChannelReady { .. }
                        | Event::OnchainWalletSynced { .. }
                        | Event::SpliceNegotiated { .. }
                        | Event::SpliceNegotiationFailed { .. }
                );
                let activity_step = if triggers_activity_reconcile(event) {
                    PostEventActivityStep::CheckpointAndReconcile
                } else {
                    PostEventActivityStep::CheckpointOnly
                };
                let commit = PostEventCommit {
                    activity_step,
                    finalize_ln_receive,
                    finalize_onchain_entries: activity_outcome.finalize_onchain_entries,
                    items: merged_items,
                    onchain_synced_txs,
                    remove_deadline,
                    run_splice_in_drive: splice_in::runs_driver(event),
                    settle_open_sends,
                };
                let phase2_tx_slot = Arc::clone(&self.phase2_tx_slot);
                let kv = self.kv.clone();
                let pending_report = onchain_outcome.pending_report;
                Ok(EventCommit::new(move || {
                    if let Some(report) = pending_report {
                        kv.onchain_sends.publish_report(report);
                    }
                    send_phase2(&phase2_tx_slot, PostEventWork::Commit(commit));
                }))
            }
            Err(unhandled) => {
                let message = unhandled.to_string();
                if is_transient_unhandled(&unhandled) {
                    if let Some(key) = retry_key
                        && (!local_items.is_empty() || !ambiguous_splice_events.is_empty())
                    {
                        let mut map = self
                            .pending_retries
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                        let existing = map.remove(&key).unwrap_or_default();
                        map.insert(
                            key,
                            PendingPhase1Retry {
                                ambiguous_splice_events,
                                items: merge_dedup(existing.items, local_items),
                            },
                        );
                    }
                    Err(EventSinkError::Transient(message))
                } else {
                    log::error!("permanent event sink error: {message}");
                    end_subscribers(
                        &self.end,
                        &self.subscriber_tx_slot,
                        End::Failed(Arc::new(unhandled)),
                    );
                    let retained = retry_key
                        .as_ref()
                        .and_then(|key| {
                            self.pending_retries
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .remove(key)
                        })
                        .map(|pending| pending.items)
                        .unwrap_or_default();
                    // Forward any captured direct broadcast intents so a signed tx is never stranded.
                    let broadcasts_only: Vec<PostEventItem> = merge_dedup(retained, local_items)
                        .into_iter()
                        .filter(|item| matches!(item, PostEventItem::BroadcastPrepared { .. }))
                        .collect();
                    if !broadcasts_only.is_empty() {
                        send_phase2(
                            &self.phase2_tx_slot,
                            PostEventWork::Commit(PostEventCommit {
                                activity_step: PostEventActivityStep::None,
                                finalize_ln_receive: None,
                                finalize_onchain_entries: Vec::new(),
                                items: broadcasts_only,
                                onchain_synced_txs: None,
                                remove_deadline: None,
                                run_splice_in_drive: false,
                                settle_open_sends: false,
                            }),
                        );
                    }
                    Err(EventSinkError::Permanent(message))
                }
            }
        }
    }
}

impl EventSink for NodeEventSink {
    fn on_event<'a>(
        &'a self,
        event: &'a Event,
        delivery: EventDelivery,
    ) -> Pin<Box<dyn Future<Output = Result<EventCommit, EventSinkError>> + Send + 'a>> {
        Box::pin(async move {
            let Some(node) = self.node.upgrade() else {
                return Err(EventSinkError::Transient("node dropped".into()));
            };
            match delivery {
                EventDelivery::Live => self.handle_live(&node, event).await,
                EventDelivery::PreStart => match self.handle_pre_start(&node, event).await {
                    Ok(()) => Ok(EventCommit::empty()),
                    Err(unhandled) => {
                        let message = unhandled.to_string();
                        if is_transient_unhandled(&unhandled) {
                            Err(EventSinkError::Transient(message))
                        } else {
                            log::error!("permanent pre-start event sink error: {message}");
                            end_subscribers(
                                &self.end,
                                &self.subscriber_tx_slot,
                                End::Failed(Arc::new(unhandled)),
                            );
                            Err(EventSinkError::Permanent(message))
                        }
                    }
                },
            }
        })
    }

    fn on_splice_watch_changed(&self) {
        if !self.splice_watch_pending.swap(true, Ordering::AcqRel) {
            send_phase2(&self.phase2_tx_slot, PostEventWork::SpliceWatchChanged);
        }
    }
}

pub(crate) struct Phase2Shutdown {
    pub(crate) phase2_tx_slot: Phase2TxSlot,
    pub(crate) task: JoinHandle<bool>,
}

struct Running {
    phase2_tx_slot: Phase2TxSlot,
    task: JoinHandle<bool>,
}

/// The Phase 2 post-commit worker and subscriber broadcast handle, running from start to stop.
pub(crate) struct Events {
    /// `None` once shutdown has been handed off.
    running: Option<Running>,
    /// Tells the loop of each new invoice's deadline.
    deadlines: mpsc::Sender<(PaymentHash, Duration)>,
    /// Set before `subscriber_tx_slot` drops; unset after then only if its task was dropped.
    end: Arc<OnceLock<End>>,
    /// Never received on: it makes subscribers and holds no sender, so it closes with the loop.
    template: broadcast::Receiver<WalletEvent>,
}

/// Startup repair outputs handed to the Phase 2 worker when the node starts.
pub(crate) struct StartupState {
    pub(crate) activity: ActivityStore,
    pub(crate) channels: EventChannels,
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
        let EventChannels {
            end,
            phase2_rx,
            phase2_tx_slot,
            splice_watch_pending,
            subscriber_tx_slot,
            template,
        } = startup.channels;
        let (deadlines, new_deadlines) = mpsc::channel(DEADLINE_CAPACITY);
        let work_subscriber_tx = Arc::clone(&subscriber_tx_slot);
        let work_end = Arc::clone(&end);
        let work = runtime.spawn(async move {
            handle_phase2(
                &node,
                &kv,
                startup.activity,
                startup.deadlines,
                startup.hand_offs,
                startup.index_scan,
                startup.max_activity_entries,
                startup.queued_onchain_send_events,
                startup.seen_deposits,
                startup.splice_events,
                startup.wallet_started_at_secs,
                Driver::new(splice_in_config, splice_slot),
                work_subscriber_tx,
                work_end,
                splice_watch_pending,
                phase2_rx,
                new_deadlines,
            )
            .await
        });
        let task = runtime.spawn(run_phase2(work, subscriber_tx_slot, Arc::clone(&end)));
        Self {
            running: Some(Running {
                phase2_tx_slot,
                task,
            }),
            deadlines,
            end,
            template,
        }
    }

    /// Hands off the Phase 2 sender slot and worker task for acknowledged 2-phase shutdown.
    pub(crate) fn begin_shutdown(&mut self) -> Option<Phase2Shutdown> {
        let Running {
            phase2_tx_slot,
            task,
        } = self.running.take()?;
        Some(Phase2Shutdown {
            phase2_tx_slot,
            task,
        })
    }

    #[cfg(test)]
    pub(crate) fn end(&mut self) -> Option<impl Future<Output = ()> + Send + 'static> {
        let Phase2Shutdown {
            phase2_tx_slot,
            task,
        } = self.begin_shutdown()?;
        close_phase2_slot(&phase2_tx_slot);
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

/// Async counterpart to [`send_failure`] so `EventSink::on_event` never needs `spawn_blocking`.
async fn send_failure_async(
    node: &Node,
    payment_hash: PaymentHash,
) -> Result<Option<FailureProvenance>, NodeError> {
    node.payment_record_async(&PaymentId(payment_hash.0))
        .await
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
        Some(payment_hash) => send_failure_async(node, payment_hash)
            .await
            .map_err(|source| failed(RecordError::Send(source)))?,
        None => None,
    };
    apply_record(kv, event, failure)
        .await
        .map_err(|source| failed(RecordError::Kv(source)))
}

#[expect(
    clippy::too_many_arguments,
    reason = "replays one pre-start event across invoices, activity, on-chain sends, and splice-ins"
)]
fn replay_one_event(
    kv: &KvStore,
    activity: &ActivityStore,
    channels: &[ChannelDetails],
    runtime: &Handle,
    source: &impl ActivitySource,
    event: &Event,
    failure: &impl Fn(PaymentHash) -> Result<Option<FailureProvenance>, NodeError>,
    ask: &impl Fn(OnchainSendId, SendQuery) -> Result<SendView, SettleError>,
) -> Result<(), RepairError> {
    if let Some(wallet_event) = translate(event) {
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
            event,
            activity::unix_now_secs(),
        ))
        .map_err(|err| match err {
            ActivityHookError::Node(source) => RepairError::ActivityNode(source),
            ActivityHookError::Store(source) => RepairError::Activity(source),
        })?;
    runtime
        .block_on(onchain_sends::replay_event(kv, activity, event, ask))
        .map_err(|source| match source {
            SettleError::Activity { source, .. } => RepairError::Activity(*source),
            SettleError::Kv(source) => RepairError::Kv(source),
            source => RepairError::OnchainSend(source),
        })?;
    runtime
        .block_on(splice_in::replay_event(kv, activity, channels, event))
        .map_err(|err| match err {
            SpliceInStoreError::Activity { source, .. } => RepairError::Activity(*source),
            SpliceInStoreError::Kv(source) => RepairError::Kv(source),
        })?;
    Ok(())
}

#[cfg(test)]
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
        replay_one_event(
            kv, activity, channels, runtime, source, &event, &failure, &ask,
        )?;
        event_handled().map_err(RepairError::EventHandled)?;
    }
    Ok(())
}

/// One-shot startup drain of any legacy `("", "", "events")` queue left from before the direct
/// `EventSink` cutover, removing the key non-lazily only once every event replays cleanly.
pub(crate) fn drain_legacy_events(
    node: &Node,
    kv: &KvStore,
    activity: &ActivityStore,
    runtime: &Handle,
) -> Result<(), RepairError> {
    let Some(bytes) = runtime
        .block_on(kv.read_optional("", "", "events"))
        .map_err(|source| {
            RepairError::Kv(kv::kv_io(
                KvOperation::Read {
                    primary: String::new(),
                    secondary: String::new(),
                    key: "events".to_string(),
                },
                source,
            ))
        })?
    else {
        return Ok(());
    };
    let events = tender_ldk_engine::decode_legacy_event_queue(&bytes)
        .map_err(RepairError::LegacyEventsDecode)?;
    let channels = node.list_channels();
    let failure = |payment_hash| send_failure(node, payment_hash);
    let ask = |id, query| onchain_sends::send_view_on_node(node, id, query);
    for event in &events {
        replay_one_event(
            kv, activity, &channels, runtime, node, event, &failure, &ask,
        )?;
    }
    runtime
        .block_on(kv.remove("", "", "events"))
        .map_err(|source| {
            RepairError::Kv(kv::kv_io(
                KvOperation::Remove {
                    primary: String::new(),
                    secondary: String::new(),
                    key: "events".to_string(),
                },
                source,
            ))
        })?;
    Ok(())
}

/// The time now, since the Unix epoch.
fn now() -> Result<Duration, Unhandled> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(Unhandled::Clock)
}

fn apply_expiry_outcomes_slot(
    due: &[(PaymentHash, Duration)],
    result: Result<Vec<(PaymentHash, ExpiryOutcome)>, ExpireBatchError>,
    deadlines: &mut Deadlines<PaymentHash>,
    subscriber_tx: &SubscriberTxSlot,
) -> Result<(), Unhandled> {
    let outcomes = match result {
        Ok(outcomes) => outcomes,
        Err(err) => {
            let (failed, unhandled) = match err {
                ExpireBatchError::Clock(source) => (None, Unhandled::Clock(source)),
                ExpireBatchError::Failed {
                    failed,
                    payment_hashes,
                    source,
                } => (
                    Some(failed),
                    Unhandled::Expiry {
                        failed,
                        payment_hashes,
                        source,
                    },
                ),
                ExpireBatchError::Unfinished {
                    payment_hashes,
                    source,
                } => (
                    None,
                    Unhandled::ExpiryUnfinished {
                        payment_hashes,
                        source,
                    },
                ),
            };
            if is_transient_unhandled(&unhandled) {
                for &(payment_hash, deadline) in due {
                    deadlines.add(payment_hash, deadline);
                }
            } else if let Some(failed_hash) = failed {
                for &(payment_hash, deadline) in due {
                    if payment_hash != failed_hash {
                        deadlines.add(payment_hash, deadline);
                    }
                }
            }
            return Err(unhandled);
        }
    };
    for (payment_hash, outcome) in outcomes {
        match outcome {
            ExpiryOutcome::Expired => {
                broadcast_event(subscriber_tx, WalletEvent::InvoiceExpired { payment_hash });
            }
            ExpiryOutcome::Open(deadline) => deadlines.add(payment_hash, deadline),
        }
    }
    Ok(())
}

/// Phase 3 of three-phase expiry: emits `InvoiceExpired` and re-arms `Open` on success (spec 04).
#[cfg(test)]
fn apply_expiry_outcomes(
    due: &[(PaymentHash, Duration)],
    result: Result<Vec<(PaymentHash, ExpiryOutcome)>, ExpireBatchError>,
    deadlines: &mut Deadlines<PaymentHash>,
    sender: &broadcast::Sender<WalletEvent>,
) -> Result<(), Unhandled> {
    let slot = Arc::new(Mutex::new(Some(sender.clone())));
    apply_expiry_outcomes_slot(due, result, deadlines, &slot)
}

/// Expires due invoices via three-phase expiry (spec 04).
async fn expire_slot(
    node: &Arc<Node>,
    kv: &KvStore,
    deadlines: &mut Deadlines<PaymentHash>,
    subscriber_tx: &SubscriberTxSlot,
) -> Result<(), Unhandled> {
    let due_entries = deadlines.due_with_deadlines(now()?);
    if due_entries.is_empty() {
        return Ok(());
    }
    let due: Vec<PaymentHash> = due_entries.iter().map(|&(hash, _)| hash).collect();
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
                            let payment_hash = bolt11.payment_hash();
                            let lookup = node
                                .inbound_payment_by_hash(&payment_hash)
                                .map_err(|source| (payment_hash, source))?;
                            Ok((bolt11, lookup))
                        })
                        .collect::<Result<Vec<_>, _>>()
                })
                .await
                .map_err(BatchLookupError::Unfinished)?
                .map_err(|(payment_hash, source)| BatchLookupError::Payments {
                    failed: payment_hash,
                    source,
                })
        },
    )
    .await;
    apply_expiry_outcomes_slot(&due_entries, result, deadlines, subscriber_tx)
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

fn phase2_backoff(step: u32) -> Duration {
    let shift = step.saturating_sub(1).min(4);
    let delay = PHASE2_RETRY_BASE.saturating_mul(1_u32 << shift);
    delay.min(PHASE2_RETRY_CAP)
}

fn handle_phase2_error(
    context: &str,
    unhandled: Unhandled,
    subscriber_tx: &SubscriberTxSlot,
    end: &OnceLock<End>,
    retry_needed: &mut bool,
) {
    if is_transient_unhandled(&unhandled) {
        log::warn!("transient Phase 2 error ({context}): {unhandled}");
        *retry_needed = true;
    } else {
        log::error!("permanent Phase 2 error ({context}): {unhandled}");
        end_subscribers(end, subscriber_tx, End::Failed(Arc::new(unhandled)));
    }
}

async fn flush_pending_finalizations(
    activity: &ActivityStore,
    pending_finalizations: &mut BTreeSet<[u8; 32]>,
    subscriber_tx: &SubscriberTxSlot,
    end: &OnceLock<End>,
) -> bool {
    let mut had_transient = false;
    let ids: Vec<[u8; 32]> = pending_finalizations.iter().copied().collect();
    for raw_id in ids {
        match activity::finalize_ln_receive(activity, PaymentId(raw_id)).await {
            Ok(()) => {
                pending_finalizations.remove(&raw_id);
            }
            Err(err) => {
                let mut transient = false;
                handle_phase2_error(
                    "finalize_ln_receive",
                    Unhandled::Activity(err),
                    subscriber_tx,
                    end,
                    &mut transient,
                );
                if transient {
                    had_transient = true;
                } else {
                    pending_finalizations.remove(&raw_id);
                }
            }
        }
    }
    had_transient
}

async fn flush_pending_onchain_finalizations(
    node: &Arc<Node>,
    activity: &ActivityStore,
    pending_onchain_finalizations: &mut HashSet<ActivityId>,
    subscriber_tx: &SubscriberTxSlot,
    end: &OnceLock<End>,
) -> bool {
    let mut had_transient = false;
    let ids: Vec<ActivityId> = pending_onchain_finalizations.iter().copied().collect();
    for id in ids {
        let res = match id {
            ActivityId::AnchorBump(txid) => activity::finalize_anchor_bump(activity, txid)
                .await
                .map(|()| activity::ChannelCloseFinalization::Completed),
            ActivityId::ChannelClose(channel_id) => {
                activity::finalize_channel_close(node, activity, channel_id).await
            }
            ActivityId::OnchainDeposit(payment_id) => {
                activity::finalize_onchain_deposit(activity, payment_id)
                    .await
                    .map(|()| activity::ChannelCloseFinalization::Completed)
            }
            ActivityId::LnReceive(_)
            | ActivityId::LnSend(_)
            | ActivityId::OnchainSend(_)
            | ActivityId::SpliceIn(_)
            | ActivityId::Unattributed(_) => {
                pending_onchain_finalizations.remove(&id);
                continue;
            }
        };
        match res {
            Ok(activity::ChannelCloseFinalization::Completed) => {
                pending_onchain_finalizations.remove(&id);
            }
            Ok(activity::ChannelCloseFinalization::Deferred) => {
                had_transient = true;
            }
            Err(err) => {
                let mut transient = false;
                handle_phase2_error(
                    "finalize_onchain_entries",
                    Unhandled::Activity(err),
                    subscriber_tx,
                    end,
                    &mut transient,
                );
                if transient {
                    had_transient = true;
                } else {
                    pending_onchain_finalizations.remove(&id);
                }
            }
        }
    }
    had_transient
}

async fn flush_pending_broadcasts(
    node: &Arc<Node>,
    pending_broadcasts: &mut BTreeSet<(OnchainSendId, [u8; 32], u32)>,
    subscriber_tx: &SubscriberTxSlot,
    end: &OnceLock<End>,
) -> bool {
    let mut had_transient = false;
    let items: Vec<(OnchainSendId, [u8; 32], u32)> = pending_broadcasts.iter().copied().collect();
    for key @ (id, pid_bytes, version) in items {
        let op_id = OnchainOperationId {
            payment_id: PaymentId(pid_bytes),
            version,
        };
        let node_ref = Arc::clone(node);
        let res = Handle::current()
            .spawn_blocking(move || onchain_sends::broadcast_prepared_on_node(&node_ref, id, op_id))
            .await;
        match res {
            Ok(Ok(())) => {
                pending_broadcasts.remove(&key);
            }
            Ok(Err(err)) => {
                let mut transient = false;
                handle_phase2_error(
                    "broadcast_prepared",
                    Unhandled::OnchainSend(err),
                    subscriber_tx,
                    end,
                    &mut transient,
                );
                if transient {
                    had_transient = true;
                } else {
                    pending_broadcasts.remove(&key);
                }
            }
            Err(join) => {
                let mut transient = false;
                handle_phase2_error(
                    "broadcast_prepared",
                    Unhandled::OnchainSend(SettleError::Ask { id, source: join }),
                    subscriber_tx,
                    end,
                    &mut transient,
                );
                if transient {
                    had_transient = true;
                } else {
                    pending_broadcasts.remove(&key);
                }
            }
        }
    }
    had_transient
}

#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "runs Phase 2 post-commit open-send settling, splice-in drive, checkpoint, and reconcile"
)]
async fn run_phase2_post_commit_work(
    node: &Arc<Node>,
    kv: &KvStore,
    state: &mut LoopState,
    subscriber_tx: &SubscriberTxSlot,
    end: &OnceLock<End>,
    pending_finalizations: &mut BTreeSet<[u8; 32]>,
    pending_onchain_finalizations: &mut HashSet<ActivityId>,
    pending_broadcasts: &mut BTreeSet<(OnchainSendId, [u8; 32], u32)>,
    needs_settle: &mut bool,
    needs_drive: &mut bool,
    startup_ln_receives_finalized: &mut bool,
    startup_onchain_finalized: &mut bool,
    activity_step: PostEventActivityStep,
) -> bool {
    let mut had_transient = false;
    if !pending_finalizations.is_empty()
        && flush_pending_finalizations(&state.activity, pending_finalizations, subscriber_tx, end)
            .await
    {
        had_transient = true;
    }
    if !pending_onchain_finalizations.is_empty()
        && flush_pending_onchain_finalizations(
            node,
            &state.activity,
            pending_onchain_finalizations,
            subscriber_tx,
            end,
        )
        .await
    {
        had_transient = true;
    }
    if !pending_broadcasts.is_empty()
        && flush_pending_broadcasts(node, pending_broadcasts, subscriber_tx, end).await
    {
        had_transient = true;
    }
    if *needs_settle {
        let mut send_events = Vec::new();
        let mut broadcasts = Vec::new();
        let res = onchain_sends::settle_open_sends_phase2(
            node,
            kv,
            &state.activity,
            &mut send_events,
            &mut broadcasts,
        )
        .await;
        // Broadcast partial events and capture deferred broadcasts even when a later send errors.
        for send_event in send_events {
            broadcast_event(subscriber_tx, WalletEvent::from(send_event));
        }
        for (id, op_id) in broadcasts {
            pending_broadcasts.insert((id, op_id.payment_id.0, op_id.version));
        }
        match res {
            Ok(()) => {
                *needs_settle = false;
            }
            Err(err) => {
                let mut transient = false;
                handle_phase2_error(
                    "settle_open_sends",
                    Unhandled::OnchainSend(err),
                    subscriber_tx,
                    end,
                    &mut transient,
                );
                if transient {
                    had_transient = true;
                } else {
                    *needs_settle = false;
                }
            }
        }
        if !pending_broadcasts.is_empty()
            && flush_pending_broadcasts(node, pending_broadcasts, subscriber_tx, end).await
        {
            had_transient = true;
        }
    }
    while let Ok(send_event) = state.queued_onchain_send_events.try_recv() {
        broadcast_event(subscriber_tx, WalletEvent::from(send_event));
    }
    if *needs_drive {
        match splice_in::drive(node, kv, &state.activity, &mut state.driver).await {
            Ok(maybe_event) => {
                if let Some(splice_event) = maybe_event {
                    broadcast_event(subscriber_tx, WalletEvent::from(splice_event));
                }
                *needs_drive = false;
            }
            Err(err) => {
                let mut transient = false;
                handle_phase2_error(
                    "splice_in_drive",
                    Unhandled::SpliceIn(err),
                    subscriber_tx,
                    end,
                    &mut transient,
                );
                if transient {
                    had_transient = true;
                } else {
                    *needs_drive = false;
                }
            }
        }
    }
    if state.activity.index_snapshot().await.index_ready {
        if !*startup_ln_receives_finalized {
            match activity::finalize_committed_ln_receives(node, &state.activity).await {
                Ok(()) => {
                    *startup_ln_receives_finalized = true;
                }
                Err(err) => {
                    let unhandled = match err {
                        ActivityHookError::Node(source) => Unhandled::ActivityNode(source),
                        ActivityHookError::Store(source) => Unhandled::Activity(source),
                    };
                    let mut transient = false;
                    handle_phase2_error(
                        "finalize_committed_ln_receives",
                        unhandled,
                        subscriber_tx,
                        end,
                        &mut transient,
                    );
                    if transient {
                        had_transient = true;
                    } else {
                        *startup_ln_receives_finalized = true;
                    }
                }
            }
        }
        if !*startup_onchain_finalized {
            match activity::finalize_committed_onchain_activity(node, &state.activity).await {
                Ok(activity::StartupOnchainFinalization::Completed) => {
                    *startup_onchain_finalized = true;
                }
                Ok(activity::StartupOnchainFinalization::Deferred) => {
                    had_transient = true;
                }
                Err(err) => {
                    let unhandled = match err {
                        ActivityHookError::Node(source) => Unhandled::ActivityNode(source),
                        ActivityHookError::Store(source) => Unhandled::Activity(source),
                    };
                    let mut transient = false;
                    handle_phase2_error(
                        "finalize_committed_onchain_activity",
                        unhandled,
                        subscriber_tx,
                        end,
                        &mut transient,
                    );
                    if transient {
                        had_transient = true;
                    } else {
                        *startup_onchain_finalized = true;
                    }
                }
            }
        }
    } else {
        state.index_scan.spawn(
            &Handle::current(),
            state.activity.clone(),
            "activity index scan retry",
        );
    }
    let run_checkpoint = !matches!(activity_step, PostEventActivityStep::None);
    let triggers_reconcile = matches!(activity_step, PostEventActivityStep::CheckpointAndReconcile);
    if run_checkpoint
        && let Err(err) = state
            .activity
            .run_checkpoint_step(state.max_activity_entries, activity::unix_now_secs())
            .await
    {
        log::warn!("activity checkpoint step failed: {err}");
    }
    if triggers_reconcile {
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
    had_transient
}

/// Phase 2 post-commit worker. Stays alive across both transient and permanent errors (closing
/// `subscriber_tx` on permanent errors so `EventsEnded` / HTTP 503 fires immediately) and exits
/// cleanly only on `phase2_rx` EOF during shutdown.
#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "single Phase 2 worker loop coordinating drains, broadcasts, settling, drive, expiry, and retries"
)]
async fn handle_phase2(
    node: &Arc<Node>,
    kv: &KvStore,
    activity: ActivityStore,
    initial_deadlines: Vec<(PaymentHash, Duration)>,
    hand_offs: HandOffs,
    index_scan: IndexScanTask,
    max_activity_entries: MaxActivityEntries,
    queued_onchain_send_events: mpsc::UnboundedReceiver<OnchainSendEvent>,
    seen_deposits: HashMap<Txid, DepositConfirmation>,
    splice_events: Vec<SpliceInEvent>,
    wallet_started_at_secs: u64,
    driver: Driver,
    subscriber_tx: SubscriberTxSlot,
    end: Arc<OnceLock<End>>,
    splice_watch_pending: Arc<AtomicBool>,
    mut phase2_rx: mpsc::UnboundedReceiver<PostEventWork>,
    mut new_deadlines: mpsc::Receiver<(PaymentHash, Duration)>,
) -> Result<(), Unhandled> {
    let mut deadlines = Deadlines::default();
    for (payment_hash, deadline) in initial_deadlines {
        deadlines.add(payment_hash, deadline);
    }
    let splice_in_config = driver.config;
    let index_ready_notify = index_scan.ready_notifier();
    let mut state = LoopState {
        activity,
        deadlines,
        driver,
        hand_offs,
        index_scan,
        max_activity_entries,
        pending_reconcile_candidate: None,
        queued_onchain_send_events,
        seen_deposits,
        splice_in_config,
        wallet_started_at_secs,
    };
    for splice_event in splice_events {
        broadcast_event(&subscriber_tx, WalletEvent::from(splice_event));
    }

    let mut pending_finalizations = BTreeSet::new();
    let mut pending_onchain_finalizations = HashSet::new();
    let mut pending_broadcasts = BTreeSet::new();
    let mut needs_settle = false;
    let mut needs_drive = true;
    let mut startup_ln_receives_finalized = false;
    let mut startup_onchain_finalized = false;
    let mut retry_step: u32 = 0;
    let mut expiry_retry_step: u32 = 0;
    let mut expiry_retry_at: Option<tokio::time::Instant> = None;
    let mut draining = false;

    let had_transient = run_phase2_post_commit_work(
        node,
        kv,
        &mut state,
        &subscriber_tx,
        &end,
        &mut pending_finalizations,
        &mut pending_onchain_finalizations,
        &mut pending_broadcasts,
        &mut needs_settle,
        &mut needs_drive,
        &mut startup_ln_receives_finalized,
        &mut startup_onchain_finalized,
        PostEventActivityStep::None,
    )
    .await;
    if had_transient {
        retry_step = 1;
    }

    loop {
        if draining {
            match phase2_rx.recv().await {
                Some(PostEventWork::Commit(commit)) => {
                    if let Some(claim_id) = commit.finalize_ln_receive {
                        pending_finalizations.insert(claim_id.0);
                        let _ = flush_pending_finalizations(
                            &state.activity,
                            &mut pending_finalizations,
                            &subscriber_tx,
                            &end,
                        )
                        .await;
                    }
                    if !commit.finalize_onchain_entries.is_empty() {
                        pending_onchain_finalizations.extend(commit.finalize_onchain_entries);
                        let _ = flush_pending_onchain_finalizations(
                            node,
                            &state.activity,
                            &mut pending_onchain_finalizations,
                            &subscriber_tx,
                            &end,
                        )
                        .await;
                    }
                    for item in commit.items {
                        if let PostEventItem::WalletEvent(event) = item {
                            broadcast_event(&subscriber_tx, event);
                        }
                    }
                    while let Ok(send_event) = state.queued_onchain_send_events.try_recv() {
                        broadcast_event(&subscriber_tx, WalletEvent::from(send_event));
                    }
                }
                Some(PostEventWork::Drain(ack_tx)) => {
                    let _ = ack_tx.send(());
                }
                Some(PostEventWork::SpliceWatchChanged) => {
                    splice_watch_pending.store(false, Ordering::Release);
                }
                None => {
                    while let Ok(send_event) = state.queued_onchain_send_events.try_recv() {
                        broadcast_event(&subscriber_tx, WalletEvent::from(send_event));
                    }
                    return Ok(());
                }
            }
            continue;
        }

        // First on every pass, so a run of ready events cannot hold an expiry back.
        let expiry_backoff_active =
            expiry_retry_at.is_some_and(|at| at > tokio::time::Instant::now());
        if !expiry_backoff_active {
            expiry_retry_at = None;
            match expire_slot(node, kv, &mut state.deadlines, &subscriber_tx).await {
                Ok(()) => {
                    expiry_retry_step = 0;
                }
                Err(err) => {
                    let mut expiry_transient = false;
                    handle_phase2_error("expire", err, &subscriber_tx, &end, &mut expiry_transient);
                    if expiry_transient {
                        expiry_retry_step = expiry_retry_step.saturating_add(1);
                        expiry_retry_at =
                            Some(tokio::time::Instant::now() + phase2_backoff(expiry_retry_step));
                    } else {
                        expiry_retry_step = 0;
                    }
                }
            }
        }
        let expiry_wait = if let Some(retry_at) = expiry_retry_at {
            // Backoff wins over already-past deadlines so transient expiry errors cannot spin.
            Some(retry_at.saturating_duration_since(tokio::time::Instant::now()))
        } else {
            match now() {
                Ok(ts) => state.deadlines.wait(ts),
                Err(err) => {
                    let mut clock_transient = false;
                    handle_phase2_error("clock", err, &subscriber_tx, &end, &mut clock_transient);
                    None
                }
            }
        };
        let retry_wait = (retry_step > 0).then(|| phase2_backoff(retry_step));
        let sleep_wait = match (expiry_wait, retry_wait) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };

        tokio::select! {
            biased;
            work = phase2_rx.recv() => {
                let Some(work) = work else {
                    while let Ok(send_event) = state.queued_onchain_send_events.try_recv() {
                        broadcast_event(&subscriber_tx, WalletEvent::from(send_event));
                    }
                    return Ok(());
                };
                match work {
                    PostEventWork::Drain(ack_tx) => {
                        draining = true;
                        let _ = ack_tx.send(());
                    }
                    PostEventWork::SpliceWatchChanged => {
                        splice_watch_pending.store(false, Ordering::Release);
                        needs_settle = true;
                        let had_transient = run_phase2_post_commit_work(
                            node,
                            kv,
                            &mut state,
                            &subscriber_tx,
                            &end,
                            &mut pending_finalizations,
                            &mut pending_onchain_finalizations,
                            &mut pending_broadcasts,
                            &mut needs_settle,
                            &mut needs_drive,
                            &mut startup_ln_receives_finalized,
                            &mut startup_onchain_finalized,
                            PostEventActivityStep::CheckpointAndReconcile,
                        )
                        .await;
                        retry_step = if had_transient { retry_step.saturating_add(1) } else { 0 };
                    }
                    PostEventWork::Commit(commit) => {
                        let mut had_transient = false;
                        if let Some(claim_id) = commit.finalize_ln_receive {
                            pending_finalizations.insert(claim_id.0);
                            if flush_pending_finalizations(
                                &state.activity,
                                &mut pending_finalizations,
                                &subscriber_tx,
                                &end,
                            )
                            .await
                            {
                                had_transient = true;
                            }
                        }
                        if !commit.finalize_onchain_entries.is_empty() {
                            pending_onchain_finalizations.extend(commit.finalize_onchain_entries);
                            if flush_pending_onchain_finalizations(
                                node,
                                &state.activity,
                                &mut pending_onchain_finalizations,
                                &subscriber_tx,
                                &end,
                            )
                            .await
                            {
                                had_transient = true;
                            }
                        }
                        if let Some(payment_hash) = commit.remove_deadline {
                            state.deadlines.remove(payment_hash);
                        }
                        if let Some(txs) = commit.onchain_synced_txs {
                            let node_for_unspent = Arc::clone(node);
                            match Handle::current()
                                .spawn_blocking(move || {
                                    node_for_unspent.onchain_payment().list_unspent()
                                })
                                .await
                            {
                                Ok(unspent) => {
                                    // Before splice-in events: spec 03 orders `onchain_received` first.
                                    for (txid, status) in detect_onchain_received(
                                        &mut state.seen_deposits,
                                        &txs,
                                        &unspent,
                                    ) {
                                        broadcast_event(
                                            &subscriber_tx,
                                            WalletEvent::OnchainReceived { txid, status },
                                        );
                                    }
                                }
                                Err(join) => {
                                    handle_phase2_error(
                                        "list_unspent",
                                        Unhandled::ListUnspent(join),
                                        &subscriber_tx,
                                        &end,
                                        &mut had_transient,
                                    );
                                }
                            }
                        }
                        for item in commit.items {
                            match item {
                                PostEventItem::BroadcastPrepared { id, op_id } => {
                                    pending_broadcasts.insert((
                                        id,
                                        op_id.payment_id.0,
                                        op_id.version,
                                    ));
                                }
                                PostEventItem::WalletEvent(event) => {
                                    broadcast_event(&subscriber_tx, event);
                                }
                            }
                        }
                        if commit.settle_open_sends {
                            needs_settle = true;
                        }
                        if commit.run_splice_in_drive {
                            needs_drive = true;
                        }
                        let post_transient = run_phase2_post_commit_work(
                            node,
                            kv,
                            &mut state,
                            &subscriber_tx,
                            &end,
                            &mut pending_finalizations,
                            &mut pending_onchain_finalizations,
                            &mut pending_broadcasts,
                            &mut needs_settle,
                            &mut needs_drive,
                            &mut startup_ln_receives_finalized,
                            &mut startup_onchain_finalized,
                            commit.activity_step,
                        )
                        .await;
                        had_transient |= post_transient;
                        retry_step = if had_transient { retry_step.saturating_add(1) } else { 0 };
                    }
                }
            }
            Some(send_event) = state.queued_onchain_send_events.recv() => {
                broadcast_event(&subscriber_tx, WalletEvent::from(send_event));
            }
            Some((payment_hash, deadline)) = new_deadlines.recv() => {
                state.deadlines.add(payment_hash, deadline);
            }
            () = index_ready_notify.notified(), if !startup_ln_receives_finalized || !startup_onchain_finalized => {
                let had_transient = run_phase2_post_commit_work(
                    node,
                    kv,
                    &mut state,
                    &subscriber_tx,
                    &end,
                    &mut pending_finalizations,
                    &mut pending_onchain_finalizations,
                    &mut pending_broadcasts,
                    &mut needs_settle,
                    &mut needs_drive,
                    &mut startup_ln_receives_finalized,
                    &mut startup_onchain_finalized,
                    PostEventActivityStep::None,
                )
                .await;
                retry_step = if had_transient { retry_step.saturating_add(1) } else { 0 };
            }
            () = tokio::time::sleep(sleep_wait.unwrap_or_default()), if sleep_wait.is_some() => {
                if retry_step > 0 {
                    let had_transient = run_phase2_post_commit_work(
                        node,
                        kv,
                        &mut state,
                        &subscriber_tx,
                        &end,
                        &mut pending_finalizations,
                        &mut pending_onchain_finalizations,
                        &mut pending_broadcasts,
                        &mut needs_settle,
                        &mut needs_drive,
                        &mut startup_ln_receives_finalized,
                        &mut startup_onchain_finalized,
                        PostEventActivityStep::None,
                    )
                    .await;
                    retry_step = if had_transient { retry_step.saturating_add(1) } else { 0 };
                }
            }
            starting = state.driver.queued() => {
                match splice_in::start(node, kv, &state.activity, &mut state.driver, starting).await {
                    Ok(Some(splice_event)) => {
                        broadcast_event(&subscriber_tx, WalletEvent::from(splice_event));
                    }
                    Ok(None) => {}
                    Err(err) => {
                        let mut transient = false;
                        handle_phase2_error(
                            "splice_in_start",
                            Unhandled::SpliceIn(err),
                            &subscriber_tx,
                            &end,
                            &mut transient,
                        );
                        if transient {
                            needs_drive = true;
                            retry_step = retry_step.saturating_add(1);
                        }
                    }
                }
            }
        }
    }
}

/// Waits for Phase 2's `work` to end, records `End::Stopped` (or `End::Failed` on panic/error)
/// before closing `subscriber_tx_slot`, and returns `true` iff `work` exited `Ok(Ok(()))`.
async fn run_phase2(
    work: JoinHandle<Result<(), Unhandled>>,
    subscriber_tx: SubscriberTxSlot,
    end: Arc<OnceLock<End>>,
) -> bool {
    let (ended, clean) = match work.await {
        Err(source) => (
            End::Failed(Arc::new(Unhandled::LoopUnfinished(source))),
            false,
        ),
        Ok(Err(unhandled)) => (End::Failed(Arc::new(unhandled)), false),
        Ok(Ok(())) => (End::Stopped, true),
    };
    end_subscribers(&end, &subscriber_tx, ended);
    clean
}

/// The loop's work from start to stop; it ends, with why, only on a failure.
#[cfg(test)]
#[expect(
    dead_code,
    reason = "retained for legacy unit tests while EventQueue remains"
)]
async fn handle(
    node: &Arc<Node>,
    kv: &KvStore,
    startup: StartupState,
    driver: Driver,
    sender: &broadcast::Sender<WalletEvent>,
    stop: &mut watch::Receiver<bool>,
    new_deadlines: &mut mpsc::Receiver<(PaymentHash, Duration)>,
) -> Result<(), Unhandled> {
    let slot = Arc::new(Mutex::new(Some(sender.clone())));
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
        expire_slot(node, kv, &mut state.deadlines, &slot).await?;
        let wait = state.deadlines.wait(now()?);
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
#[cfg(test)]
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
        let channels = EventChannels::new();
        let (stop, stopping) = watch::channel(false);
        let mut phase2_rx = channels.phase2_rx;
        tokio::spawn(async move {
            while phase2_rx.recv().await.is_some() {}
            let _ = stop.send(true);
        });
        let (deadlines, _) = mpsc::channel(DEADLINE_CAPACITY);
        let task = tokio::spawn(run_phase2(
            tokio::spawn(work(stopping)),
            channels.subscriber_tx_slot,
            Arc::clone(&channels.end),
        ));
        Events {
            running: Some(Running {
                phase2_tx_slot: channels.phase2_tx_slot,
                task,
            }),
            deadlines,
            end: channels.end,
            template: channels.template,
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

        let past_b = Duration::from_secs(10);
        let past_c = Duration::from_secs(20);
        apply_expiry_outcomes(
            &[(hash_a, past_b), (hash_open, past_c)],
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
            deadlines.due_with_deadlines(later + Duration::from_secs(1)),
            vec![(hash_open, later)]
        );

        let err = apply_expiry_outcomes(
            &[(hash_b, past_b), (hash_c, past_c)],
            Err(ExpireBatchError::Failed {
                failed: hash_b,
                payment_hashes: vec![hash_b, hash_c],
                source: Box::new(RecordError::Payments(NodeError::NotRunning)),
            }),
            &mut deadlines,
            &sender,
        )
        .unwrap_err();
        assert!(matches!(
            &err,
            Unhandled::Expiry {
                failed,
                payment_hashes,
                source,
            } if failed == &hash_b
                && payment_hashes == &[hash_b, hash_c]
                && matches!(**source, RecordError::Payments(NodeError::NotRunning))
        ));
        // Transient error restores every due hash with its original deadline.
        assert_eq!(
            deadlines.due_with_deadlines(past_c + Duration::from_secs(1)),
            vec![(hash_b, past_b), (hash_c, past_c)]
        );
        let rendered = err.to_string();
        assert!(rendered.contains(&hash_b.to_string()), "{rendered}");
        assert!(rendered.contains(&hash_c.to_string()), "{rendered}");

        let unfinished = apply_expiry_outcomes(
            &[(hash_a, past_b), (hash_b, past_c)],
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
        // Cancelled join is transient, so both due hashes are restored.
        assert_eq!(
            deadlines.due_with_deadlines(past_c + Duration::from_secs(1)),
            vec![(hash_a, past_b), (hash_b, past_c)]
        );
        let rendered = unfinished.to_string();
        assert!(rendered.contains(&hash_a.to_string()), "{rendered}");
        assert!(rendered.contains(&hash_b.to_string()), "{rendered}");
        drop(sender);
        assert_eq!(runtime.block_on(subscription.next()), Next::Ended);
    }

    #[test]
    fn phase3_permanent_expiry_error_restores_all_but_failed_hash() {
        let hash_b = PaymentHash([2; 32]);
        let hash_c = PaymentHash([3; 32]);
        let past_b = Duration::from_secs(10);
        let past_c = Duration::from_secs(20);
        let (sender, _template) = broadcast::channel::<WalletEvent>(BACKLOG);
        let mut deadlines = Deadlines::default();

        let perm = apply_expiry_outcomes(
            &[(hash_b, past_b), (hash_c, past_c)],
            Err(ExpireBatchError::Failed {
                failed: hash_b,
                payment_hashes: vec![hash_b, hash_c],
                source: Box::new(RecordError::Payments(NodeError::CorruptPaymentRecord)),
            }),
            &mut deadlines,
            &sender,
        )
        .unwrap_err();
        assert!(matches!(
            &perm,
            Unhandled::Expiry {
                failed,
                source,
                ..
            } if failed == &hash_b
                && matches!(**source, RecordError::Payments(NodeError::CorruptPaymentRecord))
        ));
        assert_eq!(
            deadlines.due_with_deadlines(past_c + Duration::from_secs(1)),
            vec![(hash_c, past_c)]
        );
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

        fn is_claim_committed(
            &self,
            _payment_hash: PaymentHash,
            _claim_id: PaymentId,
        ) -> Result<bool, NodeError> {
            Ok(false)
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

    #[expect(
        clippy::too_many_lines,
        reason = "drives Phase 2 with a fault-counting store for transient read and removal failures"
    )]
    fn assert_phase2_expiry_retries_once_without_spinning(fail_removal: bool) {
        use std::sync::atomic::AtomicUsize;

        use crate::kv::Capacity;

        struct CountingFaultStore {
            memory: Arc<Memory>,
            fail_read_key: Option<(String, String)>,
            fail_remove_key: Option<(String, String)>,
            fail_once: AtomicBool,
            target_attempts: AtomicUsize,
            first_attempt: Arc<tokio::sync::Notify>,
        }

        impl KVStoreSync for CountingFaultStore {
            fn read(&self, p: &str, s: &str, k: &str) -> io::Result<Vec<u8>> {
                if let Some((ref fs, ref fk)) = self.fail_read_key
                    && s == fs
                    && k == fk
                {
                    let n = self.target_attempts.fetch_add(1, Ordering::SeqCst) + 1;
                    if n == 1 {
                        self.first_attempt.notify_one();
                    }
                    if self.fail_once.swap(false, Ordering::SeqCst) {
                        return Err(io::Error::new(
                            io::ErrorKind::Other,
                            "transient invoice read failure",
                        ));
                    }
                }
                self.memory.read(p, s, k)
            }

            fn write(&self, p: &str, s: &str, k: &str, buf: Vec<u8>) -> io::Result<()> {
                self.memory.write(p, s, k, buf)
            }

            fn remove(&self, p: &str, s: &str, k: &str, lazy: bool) -> io::Result<()> {
                if let Some((ref fs, ref fk)) = self.fail_remove_key
                    && s == fs
                    && k == fk
                {
                    let n = self.target_attempts.fetch_add(1, Ordering::SeqCst) + 1;
                    if n == 1 {
                        self.first_attempt.notify_one();
                    }
                    if self.fail_once.swap(false, Ordering::SeqCst) {
                        return Err(io::Error::new(
                            io::ErrorKind::Other,
                            "transient open_invoice remove failure",
                        ));
                    }
                }
                self.memory.remove(p, s, k, lazy)
            }

            fn list(&self, p: &str, s: &str) -> io::Result<Vec<String>> {
                self.memory.list(p, s)
            }
        }

        impl PaginatedKVStoreSync for CountingFaultStore {
            fn list_paginated(
                &self,
                p: &str,
                s: &str,
                token: Option<PageToken>,
            ) -> io::Result<PaginatedListResponse> {
                self.memory.list_paginated(p, s, token)
            }
        }

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let now_ts = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
            let past_ts = UNIX_EPOCH + now_ts - Duration::from_hours(6);
            let hash_a = PaymentHash([0xa1; 32]);
            let hash_b = PaymentHash([0xa2; 32]);
            let hash_c = PaymentHash([0xa3; 32]);
            let key_b = kv::payment_hash_key(hash_b);

            let first_attempt = Arc::new(tokio::sync::Notify::new());
            let memory = Arc::new(Memory::default());
            let store = Arc::new(CountingFaultStore {
                memory: Arc::clone(&memory),
                fail_read_key: (!fail_removal)
                    .then(|| (kv::INVOICES_SECONDARY.into(), key_b.clone())),
                fail_remove_key: fail_removal.then(|| (kv::OPEN_INVOICES_SECONDARY.into(), key_b)),
                fail_once: AtomicBool::new(true),
                target_attempts: AtomicUsize::new(0),
                first_attempt: Arc::clone(&first_attempt),
            });
            let kv = KvStore::from_store(PaginatedKVStoreSyncWrapper(Arc::clone(&store)));
            let secp = tender_ldk_engine::bitcoin::secp256k1::Secp256k1::new();
            let secret_key =
                tender_ldk_engine::bitcoin::secp256k1::SecretKey::from_slice(&[0x55; 32]).unwrap();
            let mut initial_deadlines = Vec::new();
            for (idx, hash) in [(0_u8, hash_a), (1_u8, hash_b), (2_u8, hash_c)] {
                let bolt11 = tender_ldk_engine::lightning_invoice::InvoiceBuilder::new(
                    tender_ldk_engine::lightning_invoice::Currency::Regtest,
                )
                .description(format!("expire-retry-{idx}"))
                .payment_hash(hash)
                .payment_secret(tender_ldk_engine::lightning_types::payment::PaymentSecret(
                    [0x60 + idx; 32],
                ))
                .timestamp(past_ts + Duration::from_secs(u64::from(idx)))
                .min_final_cltv_expiry_delta(144)
                .build_signed(|digest| secp.sign_ecdsa_recoverable(digest, &secret_key))
                .unwrap();
                let ends = tender_core::invoice::deadline(bolt11.expires_at().unwrap()).unwrap();
                invoices::record(&kv, &bolt11, Capacity::Existing)
                    .await
                    .unwrap();
                initial_deadlines.push((hash, ends));
            }

            let activity = ActivityStore::new(kv.clone());
            let node = offline_node();
            let channels = EventChannels::new();
            let mut sub = Subscription(channels.template.resubscribe());
            let config = SpliceInConfig {
                lsp: node.node_id(),
                max_splice_in_fee_rate: MaxSpliceInFeeRate::default(),
                max_splice_in_fee_share: MaxSpliceInFeeShare::default(),
            };
            let mut events = Events::start(
                &Handle::current(),
                node,
                kv.clone(),
                StartupState {
                    activity,
                    channels,
                    deadlines: initial_deadlines,
                    hand_offs: HandOffs::new(crate::StuckSendAfter::default()),
                    index_scan: IndexScanTask::default(),
                    max_activity_entries: MaxActivityEntries::default(),
                    queued_onchain_send_events: kv.onchain_sends.attach_events(),
                    seen_deposits: HashMap::new(),
                    splice_events: Vec::new(),
                    wallet_started_at_secs: 0,
                },
                config,
                SpliceSlot::default(),
            );

            // Wait for the first expiry attempt to run and hit the injected fault.
            tokio::time::timeout(Duration::from_secs(5), first_attempt.notified())
                .await
                .expect("first expiry attempt did not run");
            // Sleep well below PHASE2_RETRY_BASE (250 ms): backoff must win over already-past
            // deadlines, so no 1 ms retry spin occurs.
            tokio::time::sleep(Duration::from_millis(80)).await;
            assert_eq!(
                store.target_attempts.load(Ordering::SeqCst),
                1,
                "expiry retry spun before backoff elapsed"
            );
            assert_eq!(sub.0.try_recv(), Err(broadcast::error::TryRecvError::Empty));
            if fail_removal {
                // `a` was already removed from open_invoices before `b`'s removal failed.
                assert_eq!(kv.read_open_invoice(hash_a).await.unwrap(), None);
                assert!(kv.read_open_invoice(hash_b).await.unwrap().is_some());
                assert!(kv.read_open_invoice(hash_c).await.unwrap().is_some());
            }

            // After PHASE2_RETRY_BASE, retry runs once and emits InvoiceExpired once per invoice.
            let mut emitted = Vec::new();
            for _ in 0..3 {
                let next = tokio::time::timeout(Duration::from_secs(5), sub.next())
                    .await
                    .expect("timed out waiting for retried InvoiceExpired");
                match next {
                    Next::Event(ev) => emitted.push(ev),
                    other => panic!("unexpected event stream state: {other:?}"),
                }
            }
            assert_eq!(
                emitted,
                vec![
                    WalletEvent::InvoiceExpired {
                        payment_hash: hash_a
                    },
                    WalletEvent::InvoiceExpired {
                        payment_hash: hash_b
                    },
                    WalletEvent::InvoiceExpired {
                        payment_hash: hash_c
                    },
                ]
            );
            assert_eq!(store.target_attempts.load(Ordering::SeqCst), 2);
            for hash in [hash_a, hash_b, hash_c] {
                assert_eq!(kv.read_open_invoice(hash).await.unwrap(), None);
            }

            // No duplicate emissions or extra attempts after the retry succeeds.
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(store.target_attempts.load(Ordering::SeqCst), 2);
            assert_eq!(sub.0.try_recv(), Err(broadcast::error::TryRecvError::Empty));

            if let Some(end) = events.end() {
                end.await;
            }
        });
    }

    #[test]
    fn phase2_expiry_transient_read_error_retries_with_backoff_and_emits_once() {
        assert_phase2_expiry_retries_once_without_spinning(false);
    }

    #[test]
    fn phase2_expiry_transient_removal_error_retries_with_backoff_and_emits_all_once() {
        assert_phase2_expiry_retries_once_without_spinning(true);
    }

}
