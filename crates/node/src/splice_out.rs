//! Spec 03, Sends on chain and Fee rate: a send of an exact amount or `all`, spliced out of the
//! channel with the LSP. Spec 03, Receives and the splice slot: its start excludes a buy and a
//! splice-in's.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use tender_core::amount::Sat;
use tender_core::error::ErrorKind;
use tender_core::fee_rate::{
    FeePriority, FeeRate, MaxOnchainSendFeeRate, OnchainFeeEstimates, ResolvedRate, SatPerKvb,
    SatPerVb,
};
use tender_core::network::Network;
use tender_core::onchain_send::{
    self, Amount, BumpChannel, BumpChannelState, BumpChannelView, FeeSelection, LeftOut,
    RateRefused, Refused, SignedSend, SignedState, Unspent,
};
use tender_core::receive::UnlockedSplice;
use tender_ldk_engine::bitcoin::address::{NetworkUnchecked, ParseError};
use tender_ldk_engine::bitcoin::secp256k1::PublicKey;
use tender_ldk_engine::bitcoin::{self, Address, Txid};
use tender_ldk_engine::lightning::ln::channel_state::SpliceCandidateStatus;
use tender_ldk_engine::lightning::ln::channelmanager::PaymentId;
use tender_ldk_engine::payment::ConfirmationStatus;
use tender_ldk_engine::{
    ChannelDetails, DirectBumpOutcome, FailStop, Node, NodeError, OnchainOperationId,
    OnchainSendEstimate, PreparedBroadcastOutcome, PreparedOnchainTx, SpliceBumpOutcome,
    SpliceContribution, SpliceOutRoundState, UserSpliceId,
};
use tokio::runtime::Handle;
use tokio::task::JoinError;
use tokio::time::Instant;

use crate::activity;
use crate::activity_store::{ActivityStore, CommitExtraOpsOnly};
use crate::channels::{ChannelState, closing};
use crate::detached::DetachedTasks;
use crate::kv::{KvError, KvStore, SpliceInRecordState};
use crate::onchain_sends::{
    AttemptKind, Observe, OnchainPayment, OnchainSend, OnchainSendEvent, OnchainSendId,
    OnchainSendState, OtherSends, PreparedState, Queued, Recorded, Request, Seen, SeenSigned,
    SendOracle, SendQuery, SendView, SettleError, SignedPhase, broadcast_prepared_best_effort,
    has_unrounded_send, is_active_candidate, public_bump_id, send_view_on_node,
    write_onchain_send_op,
};
use crate::pay::Attempt;
use crate::receive::SLOT_WAIT;
use crate::slot::{SpliceSlot, Starting};
use crate::splice_in::{ChannelTarget, next_user_splice_id, unlocked_splice};
use crate::{Wallet, ldk_network};

const MAX_BUMP_SPLICES: usize = 64;

/// Whether a send may proceed when an earlier open send under another `id` to the same address and
/// amount may still confirm (spec 03, Sends on chain).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DuplicateSend {
    Allow,
    Refuse,
}

/// Why a request to send on chain did not start a payment, or that its outcome is not known.
///
/// An error says nothing about the `id` as a whole and never means that paying again under a new
/// `id` is safe. To try the same payment again, repeat it under the same `id`; to learn what
/// became of it, call [`Wallet::onchain_payment`]. A new `id` is a new payment.
#[derive(Debug)]
pub struct OnchainSendError {
    id: OnchainSendId,
    reason: Box<OnchainSendReason>,
}

impl OnchainSendError {
    pub(crate) fn new(id: OnchainSendId, reason: OnchainSendReason) -> Self {
        Self {
            id,
            reason: Box::new(reason),
        }
    }

    pub const fn id(&self) -> OnchainSendId {
        self.id
    }

    pub fn reason(&self) -> &OnchainSendReason {
        &self.reason
    }

    pub fn into_reason(self) -> OnchainSendReason {
        *self.reason
    }

    pub fn kind(&self) -> ErrorKind {
        self.reason.kind()
    }
}

impl fmt::Display for OnchainSendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { id, reason } = self;
        write!(f, "send {id}: {reason}")
    }
}

impl std::error::Error for OnchainSendError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.reason.source()
    }
}

/// Why a send on chain was not made, is not known to have been, or could not be read.
#[derive(Debug, thiserror::Error)]
pub enum OnchainSendReason {
    #[error("LDK has it, but what LDK built for it was not recorded")]
    BuiltUnrecorded(#[source] KvError),
    #[error("asking LDK Node what it can send directly at {rate}")]
    CannotSendDirect {
        rate: ResolvedRate,
        #[source]
        source: NodeError,
    },
    #[error("asking LDK Node for the most it can pay at {rate}: the channel cannot splice now")]
    CannotSplice {
        rate: ResolvedRate,
        #[source]
        source: NodeError,
    },
    #[error("deciding on it: the task did not finish")]
    Decide(#[source] JoinError),
    /// The send is on record as failed.
    #[error("LDK Node refused to send {amount} directly at {rate}")]
    DirectRefused {
        amount: Amount,
        rate: FeeRate,
        #[source]
        source: NodeError,
    },
    #[error("the send has exhausted all direct-send attempt versions")]
    DirectVersionExhausted,
    #[error("another send to the same address and amount may still confirm")]
    DuplicateInFlight { existing: Box<OnchainPayment> },
    #[error("reading OS entropy for its splice")]
    Entropy(#[source] getrandom::Error),
    /// The node refuses every send until a new start (spec 01, Failure modes).
    #[error("the node has fail-stopped")]
    FailStopped(#[source] Box<FailStop>),
    /// Whether LDK took the attempt was not learned. LDK had nothing of it afterwards, so the send
    /// is on record as failed.
    #[error("asking LDK for its send: the task did not finish")]
    Lost(#[source] JoinError),
    #[error("the LSP is not connected, or its channel not yet reestablished")]
    Offline,
    #[error("its address is not of {network}, the wallet's network")]
    OtherNetwork {
        address: Box<Address<NetworkUnchecked>>,
        network: Network,
        #[source]
        source: ParseError,
    },
    #[error("the id is of another request")]
    OtherRequest { existing: Box<OnchainPayment> },
    #[error("choosing its fee rate")]
    Rate(#[source] RateRefused),
    #[error("it is refused")]
    Refused(#[source] Refused<Txid>),
    #[error("LDK Node prepared the direct send, but recording its signed transaction failed")]
    SignedUnrecorded(#[source] KvError),
    #[error(
        "not begun, as a purchase of inbound capacity or the start of another splice was still \
         under way after {waited:?}"
    )]
    SlotTaken { waited: Duration },
    /// The send is on record as failed.
    #[error("LDK Node refused to splice {amount} out at {rate}")]
    SpliceRefused {
        amount: Amount,
        rate: FeeRate,
        #[source]
        source: NodeError,
    },
    /// Another request for the send, a read of it or an event holds its record.
    #[error("its state is not known, as its record was still in use after {waited:?}")]
    StateUnknown { waited: Duration },
    #[error("the same request was made before")]
    Underway { existing: Box<OnchainPayment> },
    /// The task that makes or reads the send ended early.
    #[error("the task did not finish")]
    Unfinished(#[source] JoinError),
    #[error("reading it, or bringing its record up to date")]
    Unread(#[source] SettleError),
    /// LDK was not asked for the send.
    #[error("recording it before asking LDK for its send")]
    Unrecorded(#[source] KvError),
    /// The send is on record as being negotiated until it is next settled.
    #[error("{why}, and bringing its record up to date then failed")]
    Unsettled {
        why: Box<Self>,
        #[source]
        source: SettleError,
    },
}

/// The kind of a task's end without an output: a panic, or its runtime's shutdown.
fn unfinished(error: &JoinError) -> ErrorKind {
    if error.is_panic() {
        ErrorKind::Internal
    } else {
        ErrorKind::Transient
    }
}

fn unsettled(error: &SettleError) -> ErrorKind {
    match error {
        SettleError::Activity { .. }
        | SettleError::Broadcast { .. }
        | SettleError::CorruptPrepared { .. }
        | SettleError::Kv(_)
        | SettleError::Prepared { .. } => ErrorKind::Internal,
        SettleError::Ask { source, .. } => unfinished(source),
    }
}

impl OnchainSendReason {
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::OtherNetwork { .. }
            | Self::Rate(_)
            | Self::Refused(
                Refused::BelowDust { .. }
                | Refused::NoSpendableCoin { .. }
                | Refused::NothingToSend { .. }
                | Refused::OverMaximum { .. },
            ) => ErrorKind::Rule,
            Self::BuiltUnrecorded(_)
            | Self::DirectVersionExhausted
            | Self::Entropy(_)
            | Self::SignedUnrecorded(_)
            | Self::Unrecorded(_) => ErrorKind::Internal,
            Self::CannotSendDirect { .. }
            | Self::CannotSplice { .. }
            | Self::DirectRefused { .. }
            | Self::FailStopped(_)
            | Self::Offline
            | Self::Refused(Refused::ChannelUnusable | Refused::CloseUnresolved)
            | Self::SlotTaken { .. }
            | Self::SpliceRefused { .. }
            | Self::StateUnknown { .. } => ErrorKind::Transient,
            Self::Decide(source) | Self::Lost(source) | Self::Unfinished(source) => {
                unfinished(source)
            }
            Self::DuplicateInFlight { .. }
            | Self::OtherRequest { .. }
            | Self::Refused(Refused::SpliceUnlocked(_))
            | Self::Underway { .. } => ErrorKind::State,
            Self::Unread(source) | Self::Unsettled { source, .. } => unsettled(source),
        }
    }
}

/// Why a fee bump of an on-chain send did not proceed, or that its outcome is not known.
#[derive(Debug)]
pub struct BumpOnchainError {
    id: OnchainSendId,
    reason: Box<BumpOnchainReason>,
}

impl BumpOnchainError {
    pub(crate) fn new(id: OnchainSendId, reason: BumpOnchainReason) -> Self {
        Self {
            id,
            reason: Box::new(reason),
        }
    }

    pub const fn id(&self) -> OnchainSendId {
        self.id
    }

    pub fn reason(&self) -> &BumpOnchainReason {
        &self.reason
    }

    pub fn into_reason(self) -> BumpOnchainReason {
        *self.reason
    }

    pub fn kind(&self) -> ErrorKind {
        self.reason.kind()
    }
}

impl fmt::Display for BumpOnchainError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { id, reason } = self;
        write!(f, "bump send {id}: {reason}")
    }
}

impl std::error::Error for BumpOnchainError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.reason.source()
    }
}

/// Why a fee bump of a confirming on-chain send was refused, failed, or could not be read.
#[derive(Debug, thiserror::Error)]
pub enum BumpOnchainReason {
    #[error("a splice or fee bump is already in progress on the channel")]
    BumpInProgress { existing: Box<OnchainPayment> },
    #[error("LDK Node refused to bump the direct send to {fee_rate}")]
    CannotBumpDirect {
        fee_rate: SatPerKvb,
        #[source]
        source: NodeError,
    },
    #[error("LDK Node refused to bump the splice-out to {fee_rate}")]
    CannotBumpSplice {
        fee_rate: SatPerKvb,
        #[source]
        source: NodeError,
    },
    #[error("the channel with the LSP is not usable now")]
    ChannelUnusable,
    #[error("a closed channel still has unresolved funds")]
    CloseUnresolved,
    #[error("the send has exhausted all direct-send attempt versions")]
    DirectVersionExhausted,
    #[error("reading OS entropy for its splice bump")]
    Entropy(#[source] getrandom::Error),
    #[error("the node has fail-stopped")]
    FailStopped(#[source] Box<FailStop>),
    #[error(
        "{rate} is below the minimum replacement fee rate of {}",
        .min.sat_per_kvb()
    )]
    FeeRateBelowMinimum { min: FeeRate, rate: SatPerKvb },
    #[error("insufficient funds to bump the send to {rate}")]
    InsufficientFunds { rate: SatPerKvb },
    #[error("asking LDK to bump the send: the task did not finish")]
    Lost(#[source] JoinError),
    #[error("the send cannot be fee-bumped")]
    NotBumpable { existing: Box<OnchainPayment> },
    #[error("the send is not confirming")]
    NotConfirming { existing: Box<OnchainPayment> },
    #[error("no on-chain send exists under that id")]
    NotFound,
    #[error("the LSP is not connected, or its channel not yet reestablished")]
    Offline,
    #[error("LDK Node prepared the direct bump, but recording its signed transaction failed")]
    SignedUnrecorded(#[source] KvError),
    #[error(
        "not begun, as a purchase of inbound capacity or the start of another splice was still \
         under way after {waited:?}"
    )]
    SlotTaken { waited: Duration },
    #[error("its state is not known, as its record was still in use after {waited:?}")]
    StateUnknown { waited: Duration },
    #[error("the task did not finish")]
    Unfinished(#[source] JoinError),
    #[error("reading it, or bringing its record up to date")]
    Unread(#[source] SettleError),
    #[error("recording the bump before asking LDK")]
    Unrecorded(#[source] KvError),
    #[error("{why}, and bringing its record up to date then failed")]
    Unsettled {
        #[source]
        source: SettleError,
        why: Box<Self>,
    },
}

impl BumpOnchainReason {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::BumpInProgress { .. }
            | Self::NotBumpable { .. }
            | Self::NotConfirming { .. }
            | Self::NotFound => ErrorKind::State,
            Self::CannotBumpDirect { .. }
            | Self::CannotBumpSplice { .. }
            | Self::ChannelUnusable
            | Self::CloseUnresolved
            | Self::FailStopped(_)
            | Self::Offline
            | Self::SlotTaken { .. }
            | Self::StateUnknown { .. } => ErrorKind::Transient,
            Self::DirectVersionExhausted
            | Self::Entropy(_)
            | Self::SignedUnrecorded(_)
            | Self::Unrecorded(_) => ErrorKind::Internal,
            Self::FeeRateBelowMinimum { .. } | Self::InsufficientFunds { .. } => ErrorKind::Rule,
            Self::Lost(source) | Self::Unfinished(source) => unfinished(source),
            Self::Unread(source) | Self::Unsettled { source, .. } => unsettled(source),
        }
    }
}

/// Where a send that can be made now would be paid from.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OnchainSendSource {
    /// The on-chain wallet's confirmed, unlocked coins.
    Direct { left_out: LeftOut },
    /// The channel with the LSP.
    SpliceOut,
}

/// What a send would do if made now. [`Wallet::send_onchain`] decides again.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OnchainPreflight {
    /// What would arrive at the address.
    pub amount: Sat,
    /// The estimate the send would be made against: its priority's, or for a named rate the
    /// medium one.
    pub estimate: FeeRate,
    /// The on-chain fee, paid on top of `amount`.
    pub fee: Sat,
    /// Whether the bid exceeds the wallet's configured on-chain send fee-rate limit.
    pub over_limit: bool,
    /// The rate the send would bid.
    pub rate: ResolvedRate,
    pub source: OnchainSendSource,
}

impl OnchainPreflight {
    /// Whether the bid is below `self.estimate`.
    pub fn below_estimate(&self) -> bool {
        self.rate.fee_rate() < self.estimate
    }
}

/// What a send at each priority would do if made now.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OnchainTierPreflight {
    pub all_tiers_equal: bool,
    /// Whether no tier is above the least a send bids.
    pub at_minimum: bool,
    pub limit: MaxOnchainSendFeeRate,
    pub source: OnchainSendSource,
    /// Low, medium and high, in that order.
    pub tiers: [OnchainTierQuote; 3],
}

/// What a send at `priority` would do.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OnchainTierQuote {
    /// Whether this tier's rate is below the medium estimate.
    pub below_estimate: bool,
    pub priority: FeePriority,
    pub rate: SatPerKvb,
    /// Whether a send naming this priority is refused for its rate.
    pub over_limit: bool,
    pub outcome: TierQuoteOutcome,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TierQuoteOutcome {
    /// What would arrive and the on-chain fee on top, also for a tier over the limit.
    Available {
        amount: Sat,
        fee: Sat,
    },
    Refused(Refused<Txid>),
}

/// The channel with the LSP, as a send sees it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SendChannel {
    /// No channel is listed, and a closed channel still has unresolved `lightning_balances`.
    Closing,
    /// None is listed, in any state, and no closed channel is unresolved.
    None,
    /// Ready, but the LSP is not connected or the channel not yet reestablished.
    Offline,
    /// Usable or not, with a splice of the wallet's that has yet to lock.
    Splicing(UnlockedSplice<Txid>),
    /// Opening or closing.
    Unusable,
    Usable(ChannelTarget),
}

impl SendChannel {
    /// Of `channels`, all with the LSP. `has_negotiating` is true when another send or splice-in
    /// has an in-flight negotiating record that LDK may not list yet. `has_unresolved_close` is
    /// true while closed-channel monitors still report `lightning_balances`.
    fn of(channels: &[ChannelDetails], has_negotiating: bool, has_unresolved_close: bool) -> Self {
        let splice = channels
            .iter()
            .filter(|channel| !closing(channel))
            .find_map(unlocked_splice);
        let in_state = |state| {
            channels
                .iter()
                .find(|channel| ChannelState::from(*channel) == state)
        };
        match (splice, in_state(ChannelState::Usable)) {
            (Some(splice), _) => Self::Splicing(splice),
            (None, Some(_)) if has_negotiating => Self::Splicing(UnlockedSplice::Negotiating),
            (None, Some(usable)) => Self::Usable(usable.into()),
            (None, None) if in_state(ChannelState::Offline).is_some() => Self::Offline,
            (None, None) if channels.is_empty() && has_unresolved_close => Self::Closing,
            (None, None) if channels.is_empty() => Self::None,
            (None, None) => Self::Unusable,
        }
    }
}

/// In-flight `negotiating` records other than this send's, read before taking its lock.
#[derive(Clone, Debug, Default)]
pub(crate) struct Negotiating {
    pub(crate) sends: Vec<UserSpliceId>,
    pub(crate) splice_in: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DirectSend {
    /// What arrives (fee on top), or [`Amount::All`] for every confirmed, unlocked coin.
    pub(crate) amount: Amount,
    pub(crate) rate: FeeRate,
    pub(crate) to: Address,
}

/// A splice-out that was decided on.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SpliceOut {
    pub(crate) target: ChannelTarget,
    pub(crate) to: Address,
    /// What arrives (fee on top), or [`Amount::All`] for the most the channel allows.
    pub(crate) amount: Amount,
    /// Both the bid and the most it may pay.
    pub(crate) rate: FeeRate,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Plan {
    Direct(DirectSend),
    SpliceOut(SpliceOut),
}

/// What a send asks of LDK Node. Every call blocks.
pub(crate) trait SpliceOutNode: Clone + Send + Sync + 'static {
    /// Every channel with the LSP.
    fn channels(&self) -> Vec<ChannelDetails>;
    /// The estimate of each priority.
    fn estimates(&self) -> OnchainFeeEstimates;
    /// Why the node refuses every send, once it does.
    fn fail_stop(&self) -> Option<FailStop>;
    /// Whether LDK Node's splice watch has any round for `user_splice_id`.
    fn has_round(&self, user_splice_id: UserSpliceId) -> bool;
    /// Whether LDK still considers `user_splice_id` pending.
    fn is_splice_request_pending(&self, user_splice_id: UserSpliceId) -> bool;
    /// Whether any closed channel monitor still holds unresolved `lightning_balances`.
    fn has_unresolved_close(&self) -> bool;
    /// What spending every confirmed, unlocked coin to `to` would send and cost.
    fn estimate_direct_all(
        &self,
        to: &Address,
        rate: FeeRate,
    ) -> Result<OnchainSendEstimate, NodeError>;
    /// The fee of sending `amount` to `to` from confirmed, unlocked coins, keeping the anchor
    /// reserve.
    fn estimate_direct_fee(
        &self,
        to: &Address,
        amount: Sat,
        rate: FeeRate,
    ) -> Result<Sat, NodeError>;
    /// The most that can be spliced out to `to`, and the fee of that splice.
    fn estimate_splice_out(
        &self,
        target: ChannelTarget,
        to: &Address,
        rate: FeeRate,
    ) -> Result<OnchainSendEstimate, NodeError>;
    /// The most that can arrive at `to` by spending confirmed, unlocked on-chain coins.
    fn max_direct(&self, to: &Address, rate: FeeRate) -> Result<Sat, NodeError>;
    /// The most that can arrive at `to`.
    fn max_splice_out(
        &self,
        target: ChannelTarget,
        to: &Address,
        rate: FeeRate,
    ) -> Result<Sat, NodeError>;
    fn prepare_direct(
        &self,
        op_id: OnchainOperationId,
        send: &DirectSend,
    ) -> Result<PreparedOnchainTx, NodeError>;
    fn prepare_bump_direct(
        &self,
        op_id: OnchainOperationId,
        replaces_txids: Vec<Txid>,
        recipient: &Address,
        recipient_amount: Sat,
        fee_rate: FeeRate,
        min_confirmations: Option<u32>,
    ) -> Result<DirectBumpOutcome, NodeError>;
    fn bump_splice_out_fee(
        &self,
        target: ChannelTarget,
        expected_prior_ids: Vec<UserSpliceId>,
        fee_rate: FeeRate,
        user_splice_id: UserSpliceId,
    ) -> Result<SpliceBumpOutcome, NodeError>;
    fn splice_out(
        &self,
        splice: &SpliceOut,
        user_splice_id: UserSpliceId,
    ) -> Result<SpliceContribution, NodeError>;
    fn send_view(&self, id: OnchainSendId, query: SendQuery) -> Result<SendView, SettleError>;
    fn broadcast_prepared(
        &self,
        id: OnchainSendId,
        op_id: OnchainOperationId,
    ) -> Option<PreparedBroadcastOutcome>;
    fn unspent(&self) -> Vec<Unspent>;
}

#[derive(Clone)]
struct LspNode {
    node: Arc<Node>,
    lsp: PublicKey,
}

const fn ldk_rate(rate: FeeRate) -> bitcoin::FeeRate {
    bitcoin::FeeRate::from_sat_per_kwu(rate.sat_per_kwu())
}

/// LDK Node's cached funding estimate, raised to LDK's floor.
pub(crate) fn funding_fee_rate(node: &tender_ldk_engine::Node) -> FeeRate {
    FeeRate::from_ldk_sat_per_kwu(node.funding_fee_rate().to_sat_per_kwu())
}

/// LDK Node's cached estimates for sends on chain.
fn onchain_fee_estimates(node: &tender_ldk_engine::Node) -> OnchainFeeEstimates {
    let rate = |estimate: bitcoin::FeeRate| {
        FeeRate::from_sat_per_kwu(estimate.to_sat_per_kwu()).sat_per_kvb()
    };
    let estimates = node.onchain_fee_estimates();
    OnchainFeeEstimates {
        low: rate(estimates.low),
        medium: rate(estimates.medium),
        high: rate(estimates.high),
    }
}

impl SpliceOutNode for LspNode {
    fn channels(&self) -> Vec<ChannelDetails> {
        let mut channels = self.node.list_channels();
        channels.retain(|channel| channel.counterparty.node_id == self.lsp);
        channels
    }

    fn estimates(&self) -> OnchainFeeEstimates {
        onchain_fee_estimates(&self.node)
    }

    fn fail_stop(&self) -> Option<FailStop> {
        self.node.fail_stop()
    }

    fn has_round(&self, user_splice_id: UserSpliceId) -> bool {
        !self.node.splice_out_rounds(vec![user_splice_id]).is_empty()
    }

    fn is_splice_request_pending(&self, user_splice_id: UserSpliceId) -> bool {
        self.node.splice_request_pending(user_splice_id)
    }

    fn has_unresolved_close(&self) -> bool {
        !self.node.list_balances().lightning_balances.is_empty()
    }

    fn estimate_direct_all(
        &self,
        to: &Address,
        rate: FeeRate,
    ) -> Result<OnchainSendEstimate, NodeError> {
        self.node
            .onchain_payment()
            .estimate_send_all(to, false, Some(ldk_rate(rate)), Some(1))
    }

    fn estimate_direct_fee(
        &self,
        to: &Address,
        amount: Sat,
        rate: FeeRate,
    ) -> Result<Sat, NodeError> {
        self.node
            .onchain_payment()
            .estimate_send_fee(to, amount.0, true, Some(ldk_rate(rate)), Some(1))
            .map(Sat)
    }

    fn estimate_splice_out(
        &self,
        target: ChannelTarget,
        to: &Address,
        rate: FeeRate,
    ) -> Result<OnchainSendEstimate, NodeError> {
        let rate = Some(ldk_rate(rate));
        self.node.estimate_splice_out(
            &target.user_channel_id,
            target.counterparty_node_id,
            to,
            rate,
            rate,
        )
    }

    fn max_direct(&self, to: &Address, rate: FeeRate) -> Result<Sat, NodeError> {
        self.node
            .onchain_payment()
            .max_send_amount(to, false, Some(ldk_rate(rate)), Some(1))
            .map(Sat)
    }

    fn max_splice_out(
        &self,
        target: ChannelTarget,
        to: &Address,
        rate: FeeRate,
    ) -> Result<Sat, NodeError> {
        let rate = Some(ldk_rate(rate));
        self.node
            .max_splice_out_amount(
                &target.user_channel_id,
                target.counterparty_node_id,
                to,
                rate,
                rate,
            )
            .map(Sat)
    }

    fn prepare_direct(
        &self,
        op_id: OnchainOperationId,
        send: &DirectSend,
    ) -> Result<PreparedOnchainTx, NodeError> {
        let rate = Some(ldk_rate(send.rate));
        let onchain = self.node.onchain_payment();
        match send.amount {
            Amount::All => onchain.prepare_send_all_to_address(op_id, &send.to, rate, Some(1)),
            Amount::Exact(exact) => {
                onchain.prepare_send_to_address(op_id, &send.to, exact.sat().0, rate, Some(1))
            }
        }
    }

    fn prepare_bump_direct(
        &self,
        op_id: OnchainOperationId,
        replaces_txids: Vec<Txid>,
        recipient: &Address,
        recipient_amount: Sat,
        fee_rate: FeeRate,
        min_confirmations: Option<u32>,
    ) -> Result<DirectBumpOutcome, NodeError> {
        self.node.onchain_payment().prepare_bump_fee_rbf(
            op_id,
            replaces_txids,
            recipient,
            recipient_amount.0,
            ldk_rate(fee_rate),
            min_confirmations,
        )
    }

    fn bump_splice_out_fee(
        &self,
        target: ChannelTarget,
        expected_prior_ids: Vec<UserSpliceId>,
        fee_rate: FeeRate,
        user_splice_id: UserSpliceId,
    ) -> Result<SpliceBumpOutcome, NodeError> {
        self.node.bump_splice_out_fee(
            &target.user_channel_id,
            target.counterparty_node_id,
            expected_prior_ids,
            ldk_rate(fee_rate),
            user_splice_id,
        )
    }

    fn splice_out(
        &self,
        splice: &SpliceOut,
        user_splice_id: UserSpliceId,
    ) -> Result<SpliceContribution, NodeError> {
        let rate = Some(ldk_rate(splice.rate));
        match splice.amount {
            Amount::All => self.node.splice_out_max(
                &splice.target.user_channel_id,
                splice.target.counterparty_node_id,
                &splice.to,
                rate,
                rate,
                user_splice_id,
            ),
            Amount::Exact(exact) => self.node.splice_out(
                &splice.target.user_channel_id,
                splice.target.counterparty_node_id,
                &splice.to,
                exact.sat().0,
                rate,
                rate,
                user_splice_id,
            ),
        }
    }

    fn send_view(&self, id: OnchainSendId, query: SendQuery) -> Result<SendView, SettleError> {
        send_view_on_node(&self.node, id, query)
    }

    fn broadcast_prepared(
        &self,
        id: OnchainSendId,
        op_id: OnchainOperationId,
    ) -> Option<PreparedBroadcastOutcome> {
        broadcast_prepared_best_effort(&self.node, id, op_id)
    }

    fn unspent(&self) -> Vec<Unspent> {
        self.node
            .onchain_payment()
            .list_unspent()
            .into_iter()
            .map(|output| Unspent {
                value: Sat(output.value_sats),
                confirmed: matches!(
                    output.confirmation_status,
                    ConfirmationStatus::Confirmed { .. }
                ),
                locked: output.is_locked,
            })
            .collect()
    }
}

/// Runs `call` on the current runtime's blocking pool.
pub(crate) async fn blocking<N: SpliceOutNode, T: Send + 'static>(
    node: &N,
    call: impl FnOnce(&N) -> T + Send + 'static,
) -> Result<T, JoinError> {
    let node = node.clone();
    Handle::current().spawn_blocking(move || call(&node)).await
}

/// `SendOracle` backed by a [`SpliceOutNode`], offloading blocking calls onto the blocking pool.
pub(crate) struct SpliceOutOracle<N>(N);

pub(crate) fn oracle<N: SpliceOutNode>(node: &N) -> SpliceOutOracle<N> {
    SpliceOutOracle(node.clone())
}

impl<N: SpliceOutNode> SendOracle for SpliceOutOracle<N> {
    type Error = SettleError;

    async fn ask(&self, id: OnchainSendId, query: SendQuery) -> Result<SendView, SettleError> {
        blocking(&self.0, move |node| node.send_view(id, query))
            .await
            .map_err(|source| SettleError::Ask { id, source })?
    }

    async fn broadcast_prepared(
        &self,
        id: OnchainSendId,
        op_id: OnchainOperationId,
    ) -> Result<(), SettleError> {
        match blocking(&self.0, move |node| node.broadcast_prepared(id, op_id)).await {
            Ok(_) => Ok(()),
            Err(source) => {
                log::warn!(
                    "rebroadcasting prepared direct send {id} (version {}): task did not finish: {source}",
                    op_id.version
                );
                Ok(())
            }
        }
    }
}

/// Why the node has fail-stopped, if that is why it answered `error`.
pub(crate) fn stopped<N: SpliceOutNode>(node: &N, error: NodeError) -> Option<Box<FailStop>> {
    matches!(error, NodeError::FailStopped | NodeError::NotRunning)
        .then(|| node.fail_stop())
        .flatten()
        .map(Box::new)
}

/// `ask`'s answer about what can be paid at `rate`; `nothing` if the funds cannot pay the fee.
fn affordable<T>(
    rate: FeeRate,
    nothing: T,
    ask: impl FnOnce() -> Result<T, NodeError>,
) -> Result<T, NodeError> {
    // LDK truncates `splice_init` rates to u32 (rust-lightning `b050555cf`, `channel.rs:15875`),
    // and `bitcoin-units` `Weight * FeeRate` (`fee_rate.rs:138-140`) panics or wraps past u32.
    if u32::try_from(rate.sat_per_kwu()).is_err() {
        return Ok(nothing);
    }
    match ask() {
        Err(NodeError::InsufficientFunds) => Ok(nothing),
        answer => answer,
    }
}

const NOTHING_TO_SEND: OnchainSendEstimate = OnchainSendEstimate {
    amount_sats: 0,
    fee_sats: 0,
};

/// The most that can arrive at `to` out of the channel; zero if it cannot pay the fee.
fn most<N: SpliceOutNode>(
    node: &N,
    target: ChannelTarget,
    to: &Address,
    rate: FeeRate,
) -> Result<Sat, NodeError> {
    affordable(rate, Sat(0), || node.max_splice_out(target, to, rate))
}

/// The most that can arrive at `to` from confirmed, unlocked on-chain coins; zero if none cover
/// the fee.
fn most_direct<N: SpliceOutNode>(node: &N, to: &Address, rate: FeeRate) -> Result<Sat, NodeError> {
    affordable(rate, Sat(0), || node.max_direct(to, rate))
}

/// Where a send can be paid from now.
#[derive(Clone, Copy, Debug)]
enum Payer {
    Channel(ChannelTarget),
    Coins,
}

/// What pays a send, unless the node or the channel cannot make one now. Blocks.
fn payer<N: SpliceOutNode>(
    node: &N,
    negotiating: &Negotiating,
) -> Result<Payer, OnchainSendReason> {
    if let Some(stop) = node.fail_stop() {
        return Err(OnchainSendReason::FailStopped(Box::new(stop)));
    }
    // Check round existence before reading channels so a round created between the two shows in
    // one of them.
    let has_negotiating = negotiating.splice_in
        || has_unrounded_send(&negotiating.sends, |splice| node.has_round(splice));
    let refused = OnchainSendReason::Refused;
    let channels = node.channels();
    let has_unresolved_close = channels.is_empty() && node.has_unresolved_close();
    match SendChannel::of(&channels, has_negotiating, has_unresolved_close) {
        SendChannel::Closing => Err(refused(Refused::CloseUnresolved)),
        SendChannel::None => Ok(Payer::Coins),
        SendChannel::Offline => Err(OnchainSendReason::Offline),
        SendChannel::Splicing(splice) => Err(refused(Refused::SpliceUnlocked(splice))),
        SendChannel::Unusable => Err(refused(Refused::ChannelUnusable)),
        SendChannel::Usable(target) => Ok(Payer::Channel(target)),
    }
}

/// What a send is quoted against, read once.
enum Funds {
    Channel(ChannelTarget),
    Coins(Vec<Unspent>),
}

impl Funds {
    /// Blocks.
    fn read<N: SpliceOutNode>(
        node: &N,
        negotiating: &Negotiating,
    ) -> Result<Self, OnchainSendReason> {
        Ok(match payer(node, negotiating)? {
            Payer::Channel(target) => Self::Channel(target),
            Payer::Coins => Self::Coins(node.unspent()),
        })
    }

    fn source(&self) -> OnchainSendSource {
        match self {
            Self::Channel(_) => OnchainSendSource::SpliceOut,
            Self::Coins(unspent) => OnchainSendSource::Direct {
                left_out: onchain_send::left_out(unspent),
            },
        }
    }
}

/// What would arrive at `to` and the fee on top, sending `amount` at `rate` from `funds`, with
/// each pair read together. No limit is checked. Blocks.
fn price<N: SpliceOutNode>(
    node: &N,
    funds: &Funds,
    to: &Address,
    amount: Amount,
    rate: ResolvedRate,
) -> Result<(Sat, Sat), OnchainSendReason> {
    let at = rate.fee_rate();
    let refused = OnchainSendReason::Refused;
    match funds {
        Funds::Channel(target) => {
            let most = affordable(at, NOTHING_TO_SEND, || {
                node.estimate_splice_out(*target, to, at)
            })
            .map_err(|source| match stopped(node, source) {
                None => OnchainSendReason::CannotSplice { rate, source },
                Some(stop) => OnchainSendReason::FailStopped(stop),
            })?;
            let max = Sat(most.amount_sats);
            let arrives = match onchain_send::splice_out(max, to, amount, rate).map_err(refused)? {
                onchain_send::SpliceOut::All { .. } => max,
                onchain_send::SpliceOut::Exact { amount, .. } => amount,
            };
            Ok((arrives, Sat(most.fee_sats)))
        }
        Funds::Coins(unspent) => {
            let cannot = |source| match stopped(node, source) {
                None => OnchainSendReason::CannotSendDirect { rate, source },
                Some(stop) => OnchainSendReason::FailStopped(stop),
            };
            let most = affordable(at, NOTHING_TO_SEND, || node.estimate_direct_all(to, at))
                .map_err(cannot)?;
            let max = Sat(most.amount_sats);
            let left_out = onchain_send::left_out(unspent);
            let most_spendable = max.min(onchain_send::spendable(unspent));
            match onchain_send::direct(unspent, max, to, amount, rate).map_err(refused)? {
                onchain_send::Direct::All { .. } => Ok((most_spendable, Sat(most.fee_sats))),
                onchain_send::Direct::Exact { amount, .. } => {
                    let fee =
                        node.estimate_direct_fee(to, amount, at)
                            .map_err(|error| match error {
                                NodeError::InsufficientFunds => refused(Refused::OverMaximum {
                                    amount,
                                    left_out,
                                    max: most_spendable,
                                    rate,
                                }),
                                error => cannot(error),
                            })?;
                    Ok((amount, fee))
                }
            }
        }
    }
}

/// What `request` would send and cost, decided as [`decide`] does. Blocks.
fn quote<N: SpliceOutNode>(
    node: &N,
    request: &Request,
    limit: MaxOnchainSendFeeRate,
    negotiating: &Negotiating,
) -> Result<OnchainPreflight, OnchainSendReason> {
    let funds = Funds::read(node, negotiating)?;
    let estimates = node.estimates();
    let rate =
        onchain_send::rate(request.fee, estimates, limit).map_err(OnchainSendReason::Rate)?;
    let (amount, fee) = price(node, &funds, &request.address, request.amount, rate)?;
    Ok(OnchainPreflight {
        amount,
        estimate: FeeRate::from(request.fee.estimate(estimates)),
        fee,
        over_limit: rate.fee_rate() > FeeRate::from(limit),
        rate,
        source: funds.source(),
    })
}

/// What `amount` to `to` would send and cost at each priority, over the limit or not, from one
/// read of the funds and the estimates. Tiers at one rate are priced once. Blocks.
fn quote_tiers<N: SpliceOutNode>(
    node: &N,
    to: &Address,
    amount: Amount,
    limit: MaxOnchainSendFeeRate,
    negotiating: &Negotiating,
) -> Result<OnchainTierPreflight, OnchainSendReason> {
    let funds = Funds::read(node, negotiating)?;
    let estimates = node.estimates();
    let outcome = |rate: SatPerKvb| {
        let rate = ResolvedRate::Estimate(FeeRate::from(rate));
        match price(node, &funds, to, amount, rate) {
            Ok((amount, fee)) => Ok(TierQuoteOutcome::Available { amount, fee }),
            Err(OnchainSendReason::Refused(refused)) => Ok(TierQuoteOutcome::Refused(refused)),
            Err(reason) => Err(reason),
        }
    };
    let tier = |priority, outcome| {
        let rate = estimates.rate(priority);
        OnchainTierQuote {
            below_estimate: FeeRate::from(rate) < FeeRate::from(estimates.medium),
            priority,
            rate,
            over_limit: onchain_send::rate(FeeSelection::Priority(priority), estimates, limit)
                .is_err(),
            outcome,
        }
    };
    let low = outcome(estimates.low)?;
    let medium = if estimates.medium == estimates.low {
        low
    } else {
        outcome(estimates.medium)?
    };
    let high = if estimates.high == estimates.medium {
        medium
    } else {
        outcome(estimates.high)?
    };
    Ok(OnchainTierPreflight {
        all_tiers_equal: estimates.all_equal(),
        at_minimum: estimates.at_minimum(),
        limit,
        source: funds.source(),
        tiers: [
            tier(FeePriority::Low, low),
            tier(FeePriority::Medium, medium),
            tier(FeePriority::High, high),
        ],
    })
}

/// Decides how `request` is sent, from the channel and coins as they are now, and the estimate it
/// is decided against. Blocks.
pub(crate) fn decide<N: SpliceOutNode>(
    node: &N,
    request: &Request,
    limit: MaxOnchainSendFeeRate,
    negotiating: &Negotiating,
) -> Result<(FeeRate, Plan), OnchainSendReason> {
    let refused = OnchainSendReason::Refused;
    match payer(node, negotiating)? {
        Payer::Coins => {
            let estimates = node.estimates();
            let estimate = FeeRate::from(request.fee.estimate(estimates));
            let rate = onchain_send::rate(request.fee, estimates, limit)
                .map_err(OnchainSendReason::Rate)?;
            let unspent = node.unspent();
            let max =
                most_direct(node, &request.address, rate.fee_rate()).map_err(
                    |source| match stopped(node, source) {
                        None => OnchainSendReason::CannotSendDirect { rate, source },
                        Some(stop) => OnchainSendReason::FailStopped(stop),
                    },
                )?;
            match onchain_send::direct(&unspent, max, &request.address, request.amount, rate)
                .map_err(refused)?
            {
                onchain_send::Direct::All { rate, .. }
                | onchain_send::Direct::Exact { rate, .. } => Ok((
                    estimate,
                    Plan::Direct(DirectSend {
                        amount: request.amount,
                        rate: rate.fee_rate(),
                        to: request.address.clone(),
                    }),
                )),
            }
        }
        Payer::Channel(target) => {
            let estimates = node.estimates();
            let estimate = FeeRate::from(request.fee.estimate(estimates));
            let rate = onchain_send::rate(request.fee, estimates, limit)
                .map_err(OnchainSendReason::Rate)?;
            let max = most(node, target, &request.address, rate.fee_rate()).map_err(|source| {
                match stopped(node, source) {
                    None => OnchainSendReason::CannotSplice { rate, source },
                    Some(stop) => OnchainSendReason::FailStopped(stop),
                }
            })?;
            match onchain_send::splice_out(max, &request.address, request.amount, rate)
                .map_err(refused)?
            {
                onchain_send::SpliceOut::All { rate }
                | onchain_send::SpliceOut::Exact { rate, .. } => Ok((
                    estimate,
                    Plan::SpliceOut(SpliceOut {
                        target,
                        to: request.address.clone(),
                        amount: request.amount,
                        rate: rate.fee_rate(),
                    }),
                )),
            }
        }
    }
}

/// How long a request waits in all for the splice slot and then its send's lock.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Patience {
    pub(crate) until: Instant,
    pub(crate) wait: Duration,
}

impl Patience {
    fn from_now(wait: Duration) -> Self {
        Self {
            until: Instant::now() + wait,
            wait,
        }
    }

    #[cfg(test)]
    pub(crate) fn from_now_for_test(wait: Duration) -> Self {
        Self::from_now(wait)
    }
}

/// What makes sends on chain.
#[derive(Clone)]
struct Sender<N> {
    activity: ActivityStore,
    detached: DetachedTasks,
    kv: KvStore,
    limit: MaxOnchainSendFeeRate,
    node: N,
}

impl<N: SpliceOutNode> Sender<N> {
    /// Makes the send of `id`, holding the splice slot, then the send's lock, until LDK's answer
    /// is on record.
    async fn send(
        self,
        starting: Starting,
        id: OnchainSendId,
        request: Request,
        duplicate: DuplicateSend,
        patience: Patience,
    ) -> Result<(Attempt, OnchainPayment), OnchainSendError> {
        let Self {
            activity,
            kv,
            limit,
            node,
            ..
        } = self;
        // Check `id` itself before other sends so a repeat under `id` reports itself (spec 03).
        kv.no_onchain_send_in_the_way(&activity, id, &request, &node, patience)
            .await?;
        let match_request = match duplicate {
            DuplicateSend::Allow => None,
            DuplicateSend::Refuse => Some(&request),
        };
        // Settle and check other open sends before taking `id`'s lock (never hold two send locks).
        let OtherSends {
            duplicate,
            negotiating: sends,
        } = kv
            .settle_and_check_other_onchain_sends(
                &activity,
                Some(id),
                match_request,
                &oracle(&node),
            )
            .await
            .map_err(|source| OnchainSendError::new(id, OnchainSendReason::Unread(source)))?;
        if let Some(existing) = duplicate {
            return Err(OnchainSendError::new(
                id,
                OnchainSendReason::DuplicateInFlight { existing },
            ));
        }
        let splice_in = kv
            .list_splice_ins()
            .await
            .map_err(|source| {
                OnchainSendError::new(id, OnchainSendReason::Unread(SettleError::Kv(source)))
            })?
            .records
            .iter()
            .any(|record| matches!(record.state, SpliceInRecordState::Negotiating));
        let cleared = kv
            .clear_onchain_send(activity, starting, id, request, node, patience)
            .await?;
        cleared
            .decide(limit, Negotiating { sends, splice_in })
            .await?
            .begin()
            .await?
            .make()
            .await
    }

    /// Why the send of `id` is not begun once `patience` for the slot has run out: an earlier one
    /// under its id, if that is in its way too.
    async fn not_begun(
        self,
        id: OnchainSendId,
        request: Request,
        patience: Patience,
    ) -> Result<(Attempt, OnchainPayment), OnchainSendError> {
        let waited = patience.wait;
        self.kv
            .no_onchain_send_in_the_way(&self.activity, id, &request, &self.node, patience)
            .await?;
        Err(OnchainSendError::new(
            id,
            OnchainSendReason::SlotTaken { waited },
        ))
    }

    /// Makes the send on `runtime`. A caller gone while this waits for the slot, `wait` at most,
    /// sends nothing; after that the send goes on without it.
    async fn send_on(
        self,
        runtime: &Handle,
        slot: &SpliceSlot,
        wait: Duration,
        id: OnchainSendId,
        request: Request,
        duplicate: DuplicateSend,
    ) -> Result<(Attempt, OnchainPayment), OnchainSendError> {
        let patience = Patience::from_now(wait);
        let waiting = {
            // The caller's task may be on no runtime, and a timer takes the current one's.
            let _entered = runtime.enter();
            tokio::time::timeout_at(patience.until, slot.start())
        };
        let detached = self.detached.clone();
        let task = match waiting.await {
            Err(_) => detached.spawn_tracked(runtime, self.not_begun(id, request, patience)),
            Ok(starting) => detached.spawn_tracked(
                runtime,
                self.send(starting, id, request, duplicate, patience),
            ),
        };
        task.await
            .map_err(|source| OnchainSendError::new(id, OnchainSendReason::Unfinished(source)))?
    }
}

/// What the other sends and splices on record say of `request`, from reads alone: no send's lock,
/// no splice slot, no write.
async fn inspect<N: SpliceOutNode>(
    kv: &KvStore,
    node: &N,
    request: &Request,
    duplicate: DuplicateSend,
) -> Result<Negotiating, OnchainSendReason> {
    let stop = blocking(node, N::fail_stop)
        .await
        .map_err(OnchainSendReason::Decide)?;
    if let Some(stop) = stop {
        return Err(OnchainSendReason::FailStopped(Box::new(stop)));
    }
    let match_request = match duplicate {
        DuplicateSend::Allow => None,
        DuplicateSend::Refuse => Some(request),
    };
    let OtherSends {
        duplicate,
        negotiating: sends,
    } = kv
        .inspect_other_onchain_sends_readonly(match_request, &oracle(node))
        .await
        .map_err(OnchainSendReason::Unread)?;
    if let Some(existing) = duplicate {
        return Err(OnchainSendReason::DuplicateInFlight { existing });
    }
    let splice_in = kv
        .list_splice_ins()
        .await
        .map_err(|source| OnchainSendReason::Unread(SettleError::Kv(source)))?
        .records
        .iter()
        .any(|record| matches!(record.state, SpliceInRecordState::Negotiating));
    Ok(Negotiating { sends, splice_in })
}

/// What `request` would do if sent now.
async fn preflight<N: SpliceOutNode>(
    kv: KvStore,
    node: N,
    limit: MaxOnchainSendFeeRate,
    request: Request,
    duplicate: DuplicateSend,
) -> Result<OnchainPreflight, OnchainSendReason> {
    let negotiating = inspect(&kv, &node, &request, duplicate).await?;
    blocking(&node, move |node| {
        quote(node, &request, limit, &negotiating)
    })
    .await
    .map_err(OnchainSendReason::Decide)?
}

/// What `amount` to `to` would do if sent now at each priority.
async fn preflight_tiers<N: SpliceOutNode>(
    kv: KvStore,
    node: N,
    limit: MaxOnchainSendFeeRate,
    to: Address,
    amount: Amount,
    duplicate: DuplicateSend,
) -> Result<OnchainTierPreflight, OnchainSendReason> {
    // Another send is a duplicate by its address and amount, whatever its fee.
    let request = Request {
        address: to,
        amount,
        fee: FeeSelection::default(),
    };
    let negotiating = inspect(&kv, &node, &request, duplicate).await?;
    blocking(&node, move |node| {
        quote_tiers(node, &request.address, amount, limit, &negotiating)
    })
    .await
    .map_err(OnchainSendReason::Decide)?
}

/// What fee-bumps confirming sends on chain.
#[derive(Clone)]
struct Bumper<N> {
    activity: ActivityStore,
    detached: DetachedTasks,
    kv: KvStore,
    node: N,
}

impl<N: SpliceOutNode> Bumper<N> {
    async fn bump_on(
        self,
        runtime: &Handle,
        slot: &SpliceSlot,
        wait: Duration,
        id: OnchainSendId,
        fee_rate: SatPerKvb,
    ) -> Result<OnchainPayment, BumpOnchainError> {
        let patience = Patience::from_now(wait);
        let waiting = {
            let _entered = runtime.enter();
            tokio::time::timeout_at(patience.until, slot.start())
        };
        let starting = waiting.await.map_err(|_| {
            BumpOnchainError::new(id, BumpOnchainReason::SlotTaken { waited: wait })
        })?;
        let detached = self.detached.clone();
        detached
            .spawn_tracked(runtime, self.bump(starting, id, fee_rate, patience))
            .await
            .map_err(|source| BumpOnchainError::new(id, BumpOnchainReason::Unfinished(source)))?
    }

    async fn bump(
        self,
        _starting: Starting,
        id: OnchainSendId,
        fee_rate: SatPerKvb,
        patience: Patience,
    ) -> Result<OnchainPayment, BumpOnchainError> {
        let Self {
            activity, kv, node, ..
        } = self;
        let held = kv.lock_onchain_send(id, patience).await.map_err(|err| {
            let reason = match err.into_reason() {
                OnchainSendReason::StateUnknown { waited } => {
                    BumpOnchainReason::StateUnknown { waited }
                }
                OnchainSendReason::Unread(source) => BumpOnchainReason::Unread(source),
                _ => unreachable!("lock_onchain_send only returns StateUnknown"),
            };
            BumpOnchainError::new(id, reason)
        })?;
        let Some((before, view)) = kv
            .settled_onchain_send(&activity, &held, &node)
            .await
            .map_err(|err| {
                let reason = match err.into_reason() {
                    OnchainSendReason::Unread(source) => BumpOnchainReason::Unread(source),
                    _ => unreachable!("settled_onchain_send only returns Unread"),
                };
                BumpOnchainError::new(id, reason)
            })?
        else {
            return Err(BumpOnchainError::new(id, BumpOnchainReason::NotFound));
        };
        let send = before.clone().with_signed_rounds(&view.splices);
        let payment = send.payment(id, &view);
        if !matches!(
            payment.state,
            OnchainSendState::Signed(SignedSend {
                state: SignedState::Confirming,
                ..
            })
        ) {
            return Err(BumpOnchainError::new(
                id,
                BumpOnchainReason::NotConfirming {
                    existing: Box::new(payment),
                },
            ));
        }
        if let Some(stop) = blocking(&node, SpliceOutNode::fail_stop)
            .await
            .map_err(|source| BumpOnchainError::new(id, BumpOnchainReason::Lost(source)))?
        {
            return Err(BumpOnchainError::new(
                id,
                BumpOnchainReason::FailStopped(Box::new(stop)),
            ));
        }
        let checked_rate = onchain_send::check_bump_rate(fee_rate).map_err(|_| {
            BumpOnchainError::new(id, BumpOnchainReason::InsufficientFunds { rate: fee_rate })
        })?;
        let has_signed_splice = view
            .splices
            .rounds
            .iter()
            .any(|round| round.state == SpliceOutRoundState::Signed);
        let has_signed_direct =
            matches!(send.attempt.kind, AttemptKind::Direct { .. }) && send.attempt.built.is_some();
        match (has_signed_direct, has_signed_splice) {
            (true, true) | (false, false) => Err(BumpOnchainError::new(
                id,
                BumpOnchainReason::NotBumpable {
                    existing: Box::new(payment),
                },
            )),
            (true, false) => {
                bump_direct(
                    activity,
                    kv,
                    node,
                    held,
                    send,
                    view,
                    payment,
                    fee_rate,
                    checked_rate,
                )
                .await
            }
            (false, true) => {
                bump_splice(
                    kv,
                    node,
                    held,
                    before,
                    send,
                    view,
                    payment,
                    fee_rate,
                    checked_rate,
                )
                .await
            }
        }
    }
}

async fn settle_after_direct_refusal<N: SpliceOutNode>(
    activity: &ActivityStore,
    kv: &KvStore,
    node: &N,
    held: &crate::onchain_sends::SendLock,
    send: OnchainSend,
    why: BumpOnchainReason,
) -> Result<OnchainPayment, BumpOnchainError> {
    let id = held.id;
    let (settled, view) = match kv
        .settle_held_send(
            activity,
            held,
            send,
            None,
            Queued::SinceTheStart,
            Observe::OutsideLoop,
            &oracle(node),
        )
        .await
    {
        Ok(settled) => settled,
        Err(source) => {
            return Err(BumpOnchainError::new(
                id,
                BumpOnchainReason::Unsettled {
                    source,
                    why: Box::new(why),
                },
            ));
        }
    };
    if view.direct.prepared == PreparedState::Corrupt {
        return Err(BumpOnchainError::new(
            id,
            BumpOnchainReason::Unread(SettleError::CorruptPrepared {
                id,
                version: settled.pending_direct_op_id(id).map_or(0, |op| op.version),
            }),
        ));
    }
    if matches!(view.direct.prepared, PreparedState::Found(_)) {
        return Ok(settled.payment(id, &view));
    }
    let refreshed = settled.payment(id, &view);
    if matches!(why, BumpOnchainReason::CannotBumpDirect { .. })
        && !matches!(
            refreshed.state,
            OnchainSendState::Signed(SignedSend {
                state: SignedState::Confirming,
                ..
            })
        )
    {
        return Err(BumpOnchainError::new(
            id,
            BumpOnchainReason::NotConfirming {
                existing: Box::new(refreshed),
            },
        ));
    }
    Err(BumpOnchainError::new(id, why))
}

async fn finish_direct_bump_broadcast<N: SpliceOutNode>(
    kv: &KvStore,
    node: &N,
    held: &crate::onchain_sends::SendLock,
    signed: OnchainSend,
    view: &SendView,
    op_id: OnchainOperationId,
    prepared: PreparedOnchainTx,
) -> OnchainPayment {
    let id = held.id;
    let version = op_id.version;
    let broadcast = blocking(node, move |node| node.broadcast_prepared(id, op_id)).await;
    match broadcast {
        Ok(Some(PreparedBroadcastOutcome::Skipped { .. })) => {
            let query = signed.query(id);
            match blocking(node, move |node| node.send_view(id, query)).await {
                Ok(Ok(refreshed_view)) => {
                    let refreshed = signed.payment(id, &refreshed_view);
                    let signed_open = refreshed_view.is_open(&signed);
                    kv.onchain_sends.set_open(held, signed_open);
                    if let OnchainSendState::Signed(shown) = refreshed.state {
                        let current = SeenSigned {
                            phase: SignedPhase::from(shown.state),
                            txid: shown.version.txid,
                        };
                        let retain = if signed_open { Seen::Keep } else { Seen::Drop };
                        if kv.onchain_sends.observe_seen(held, current, retain) {
                            kv.onchain_sends.emit(current.phase.event(id, current.txid));
                        }
                    }
                    return refreshed;
                }
                Ok(Err(source)) => {
                    log::warn!(
                        "refreshing direct bump {id} (version {version}) after skip: {source}"
                    );
                }
                Err(source) => {
                    log::warn!(
                        "refreshing direct bump {id} (version {version}) after skip: \
                         task did not finish: {source}"
                    );
                }
            }
            return signed.payment(id, view);
        }
        Ok(Some(PreparedBroadcastOutcome::Broadcast { .. }) | None) => {}
        Err(source) => {
            log::warn!(
                "broadcasting direct bump {id} (version {version}): task did not finish: {source}"
            );
        }
    }
    let current = SeenSigned {
        phase: SignedPhase::Confirming,
        txid: prepared.txid,
    };
    kv.onchain_sends.set_open(held, true);
    if kv.onchain_sends.observe_seen(held, current, Seen::Keep) {
        kv.onchain_sends.emit(OnchainSendEvent::Confirming {
            id,
            txid: prepared.txid,
        });
    }
    signed.payment(id, view)
}

/// The txids of `send` that no splice round made, oldest first.
fn direct_txids(send: &OnchainSend, view: &SendView) -> Vec<Txid> {
    match &send.recorded {
        Recorded::Signed(signed) => signed
            .versions
            .iter()
            .map(|version| version.txid)
            .filter(|txid| !view.splices.rounds.iter().any(|round| round.txid == *txid))
            .collect(),
        Recorded::Failed(_) | Recorded::Negotiating => Vec::new(),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "holds the locked direct bump context across prepare, persist, and broadcast"
)]
async fn bump_direct<N: SpliceOutNode>(
    activity: ActivityStore,
    kv: KvStore,
    node: N,
    held: crate::onchain_sends::SendLock,
    mut send: OnchainSend,
    view: SendView,
    payment: OnchainPayment,
    fee_rate: SatPerKvb,
    checked_rate: FeeRate,
) -> Result<OnchainPayment, BumpOnchainError> {
    let id = held.id;
    let close_blocked = blocking(&node, |node| {
        node.channels().is_empty() && node.has_unresolved_close()
    })
    .await
    .map_err(|source| BumpOnchainError::new(id, BumpOnchainReason::Lost(source)))?;
    if close_blocked {
        return Err(BumpOnchainError::new(
            id,
            BumpOnchainReason::CloseUnresolved,
        ));
    }
    let replaces_txids = direct_txids(&send, &view);
    let Some(built) = send.attempt.built.filter(|_| !replaces_txids.is_empty()) else {
        return Err(BumpOnchainError::new(
            id,
            BumpOnchainReason::NotBumpable {
                existing: Box::new(payment),
            },
        ));
    };
    let version = send.next_direct_version;
    let next = version
        .checked_add(1)
        .ok_or_else(|| BumpOnchainError::new(id, BumpOnchainReason::DirectVersionExhausted))?;
    if let Recorded::Signed(signed) = &mut send.recorded {
        signed.pending_direct_bump = Some(version);
    }
    send.next_direct_version = next;
    kv.write_onchain_send(&held, &send)
        .await
        .map_err(|source| BumpOnchainError::new(id, BumpOnchainReason::Unrecorded(source)))?;
    let op_id = OnchainOperationId {
        payment_id: PaymentId(id.0),
        version,
    };
    let recipient = send.request.address.clone();
    let answer = blocking(&node, move |node| {
        node.prepare_bump_direct(
            op_id,
            replaces_txids,
            &recipient,
            built.amount,
            checked_rate,
            Some(1),
        )
        .map_err(|source| (stopped(node, source), source))
    })
    .await;
    let why = match answer {
        Err(source) => return Err(BumpOnchainError::new(id, BumpOnchainReason::Lost(source))),
        Ok(Ok(DirectBumpOutcome::Prepared(prepared))) => {
            let signed = send.with_prepared(prepared);
            activity::record_onchain_send_with_ops(
                &activity,
                id,
                &signed,
                &view,
                activity::OnchainSendWriteMode::Upsert,
                activity::OnchainSendFinalization::Defer,
                activity::unix_now_secs(),
                vec![write_onchain_send_op(id, &signed)],
                CommitExtraOpsOnly,
            )
            .await
            .map_err(|err| BumpOnchainError::new(id, BumpOnchainReason::SignedUnrecorded(err)))?;
            kv.onchain_sends.clear_settled(&held, &signed);
            return Ok(finish_direct_bump_broadcast(
                &kv, &node, &held, signed, &view, op_id, prepared,
            )
            .await);
        }
        Ok(Ok(DirectBumpOutcome::FeeRateTooLow {
            min_fee_rate_sat_per_kwu,
        })) => BumpOnchainReason::FeeRateBelowMinimum {
            min: FeeRate::from_sat_per_kwu(min_fee_rate_sat_per_kwu),
            rate: fee_rate,
        },
        Ok(Err((Some(stop), _))) => {
            return Err(BumpOnchainError::new(
                id,
                BumpOnchainReason::FailStopped(stop),
            ));
        }
        Ok(Err((None, NodeError::ChannelCloseUnresolved))) => BumpOnchainReason::CloseUnresolved,
        Ok(Err((None, NodeError::InsufficientFunds | NodeError::InvalidFeeRate))) => {
            BumpOnchainReason::InsufficientFunds { rate: fee_rate }
        }
        Ok(Err((None, source))) => BumpOnchainReason::CannotBumpDirect { fee_rate, source },
    };
    settle_after_direct_refusal(&activity, &kv, &node, &held, send, why).await
}

async fn refresh_full_splice_view<N: SpliceOutNode>(
    kv: &KvStore,
    node: &N,
    held: &crate::onchain_sends::SendLock,
    send: &mut OnchainSend,
) -> Result<OnchainPayment, SettleError> {
    let id = held.id;
    let query = send.query(id);
    let full_view = blocking(node, move |node| node.send_view(id, query))
        .await
        .map_err(|source| SettleError::Ask { id, source })??;
    let full_send = send.clone().with_signed_rounds(&full_view.splices);
    if full_send != *send {
        kv.write_onchain_send(held, &full_send).await?;
        kv.onchain_sends.clear_settled(held, &full_send);
        kv.onchain_sends.set_open(held, true);
        full_send.log_replaced_signed_rounds(id, send, &full_view.splices);
        *send = full_send;
    }
    Ok(send.payment(id, &full_view))
}

/// Once LDK holds `bump_id`, refreshes and persists newly signed splice rounds against the full
/// splice set so subsequent reads agree with the handover baseline. Returns terminal states
/// directly; whenever the full view is still confirming, queries the prior splice ids (excluding
/// `bump_id`) for the handover baseline, re-reading the full set if the send settled in between.
async fn refresh_splice_bump_baseline<N: SpliceOutNode>(
    kv: &KvStore,
    node: &N,
    held: &crate::onchain_sends::SendLock,
    materialized: &OnchainSend,
    mut send: OnchainSend,
    bump_id: UserSpliceId,
) -> Result<OnchainPayment, SettleError> {
    let id = held.id;
    let full_payment = refresh_full_splice_view(kv, node, held, &mut send).await?;
    if !matches!(
        full_payment.state,
        OnchainSendState::Signed(SignedSend {
            state: SignedState::Confirming,
            ..
        })
    ) {
        return Ok(OnchainPayment {
            bump_id: Some(public_bump_id(bump_id)),
            ..full_payment
        });
    }
    let prior_query = materialized.query(id);
    let prior_view = blocking(node, move |node| node.send_view(id, prior_query))
        .await
        .map_err(|source| SettleError::Ask { id, source })??;
    let prior_payment = materialized
        .clone()
        .with_signed_rounds(&prior_view.splices)
        .payment(id, &prior_view);
    if matches!(
        prior_payment.state,
        OnchainSendState::Signed(SignedSend {
            state: SignedState::Confirming,
            ..
        })
    ) {
        return Ok(OnchainPayment {
            bump_id: Some(public_bump_id(bump_id)),
            ..prior_payment
        });
    }
    let refreshed_full = refresh_full_splice_view(kv, node, held, &mut send).await?;
    Ok(OnchainPayment {
        bump_id: Some(public_bump_id(bump_id)),
        ..refreshed_full
    })
}

async fn pop_bump_splice_id<N: SpliceOutNode>(
    kv: &KvStore,
    node: &N,
    held: &crate::onchain_sends::SendLock,
    materialized: &OnchainSend,
    mut send: OnchainSend,
    bump_id: UserSpliceId,
    why: BumpOnchainReason,
) -> Result<OnchainPayment, BumpOnchainError> {
    let id = held.id;
    let in_ldk = match blocking(node, move |node| {
        node.is_splice_request_pending(bump_id) || node.has_round(bump_id)
    })
    .await
    {
        Ok(in_ldk) => in_ldk,
        Err(source) => {
            return Err(BumpOnchainError::new(
                id,
                BumpOnchainReason::Unsettled {
                    source: SettleError::Ask { id, source },
                    why: Box::new(why),
                },
            ));
        }
    };
    if in_ldk {
        return refresh_splice_bump_baseline(kv, node, held, materialized, send, bump_id)
            .await
            .map_err(|source| {
                BumpOnchainError::new(
                    id,
                    BumpOnchainReason::Unsettled {
                        source,
                        why: Box::new(why),
                    },
                )
            });
    }
    if let Recorded::Signed(signed) = &mut send.recorded
        && signed.bump_splices.last() == Some(&bump_id)
    {
        signed.bump_splices.pop();
        if let Err(source) = kv.write_onchain_send(held, &send).await {
            return Err(BumpOnchainError::new(
                id,
                BumpOnchainReason::Unsettled {
                    source: SettleError::Kv(source),
                    why: Box::new(why),
                },
            ));
        }
    }
    Err(BumpOnchainError::new(id, why))
}

fn classify_bump_channels(
    channels: &[ChannelDetails],
    expected_prior_ids: &[UserSpliceId],
) -> BumpChannel<ChannelTarget> {
    let views: Vec<_> = channels
        .iter()
        .map(|channel| {
            let (has_active_candidate, has_send_negotiated_candidate) =
                match channel.splice_details.as_ref() {
                    None => (false, false),
                    Some(details) => {
                        let has_active = details
                            .candidates
                            .iter()
                            .any(|candidate| is_active_candidate(&candidate.status));
                        let has_negotiated = details.confirmed_candidate.is_none()
                            && details.candidates.iter().any(|candidate| {
                                matches!(candidate.status, SpliceCandidateStatus::Negotiated { .. })
                                    && candidate
                                        .contribution
                                        .as_ref()
                                        .and_then(|contribution| contribution.user_splice_id)
                                        .is_some_and(|uid| expected_prior_ids.contains(&uid))
                            });
                        (has_active, has_negotiated)
                    }
                };
            let state = match ChannelState::from(channel) {
                ChannelState::Closing => BumpChannelState::Closing,
                ChannelState::Offline => BumpChannelState::Offline,
                ChannelState::Opening => BumpChannelState::Opening,
                ChannelState::Usable => BumpChannelState::Usable,
            };
            BumpChannelView {
                target: ChannelTarget::from(channel),
                state,
                has_active_candidate,
                has_send_negotiated_candidate,
            }
        })
        .collect();
    onchain_send::bump_channel(&views)
}

#[expect(
    clippy::too_many_arguments,
    reason = "holds the locked splice bump context across persist and LDK handoff"
)]
async fn bump_splice<N: SpliceOutNode>(
    kv: KvStore,
    node: N,
    held: crate::onchain_sends::SendLock,
    before: OnchainSend,
    mut send: OnchainSend,
    view: SendView,
    payment: OnchainPayment,
    fee_rate: SatPerKvb,
    checked_rate: FeeRate,
) -> Result<OnchainPayment, BumpOnchainError> {
    let id = held.id;
    let channels = blocking(&node, SpliceOutNode::channels)
        .await
        .map_err(|source| BumpOnchainError::new(id, BumpOnchainReason::Lost(source)))?;
    let expected_prior_ids = send.user_splice_ids();
    let target = match classify_bump_channels(&channels, &expected_prior_ids) {
        BumpChannel::Negotiating => {
            return Err(BumpOnchainError::new(
                id,
                BumpOnchainReason::BumpInProgress {
                    existing: Box::new(payment),
                },
            ));
        }
        BumpChannel::NoPendingSplice => {
            return Err(BumpOnchainError::new(
                id,
                BumpOnchainReason::NotBumpable {
                    existing: Box::new(payment),
                },
            ));
        }
        BumpChannel::Offline => return Err(BumpOnchainError::new(id, BumpOnchainReason::Offline)),
        BumpChannel::Unusable => {
            return Err(BumpOnchainError::new(
                id,
                BumpOnchainReason::ChannelUnusable,
            ));
        }
        BumpChannel::Usable(target) => target,
    };
    if send.bump_splices().len() >= MAX_BUMP_SPLICES {
        return Err(BumpOnchainError::new(
            id,
            BumpOnchainReason::NotBumpable {
                existing: Box::new(payment),
            },
        ));
    }
    let bump_id = next_user_splice_id()
        .map_err(|source| BumpOnchainError::new(id, BumpOnchainReason::Entropy(source)))?;
    let materialized = send.clone();
    if let Recorded::Signed(signed) = &mut send.recorded {
        signed.bump_splices.push(bump_id);
    }
    kv.write_onchain_send(&held, &send)
        .await
        .map_err(|source| BumpOnchainError::new(id, BumpOnchainReason::Unrecorded(source)))?;
    if materialized != before {
        kv.onchain_sends.clear_settled(&held, &send);
        kv.onchain_sends.set_open(&held, true);
        materialized.log_replaced_signed_rounds(id, &before, &view.splices);
    }
    let answer = blocking(&node, move |node| {
        node.bump_splice_out_fee(target, expected_prior_ids, checked_rate, bump_id)
            .map_err(|source| (stopped(node, source), source))
    })
    .await;
    let why = match answer {
        Err(source) => return Err(BumpOnchainError::new(id, BumpOnchainReason::Lost(source))),
        Ok(Ok(SpliceBumpOutcome::Bumped(_))) => {
            return refresh_splice_bump_baseline(&kv, &node, &held, &materialized, send, bump_id)
                .await
                .map_err(|err| match err {
                    SettleError::Ask { source, .. } => {
                        BumpOnchainError::new(id, BumpOnchainReason::Lost(source))
                    }
                    source => BumpOnchainError::new(id, BumpOnchainReason::Unread(source)),
                });
        }
        Ok(Ok(SpliceBumpOutcome::FeeRateTooLow {
            min_fee_rate_sat_per_kwu,
        })) => BumpOnchainReason::FeeRateBelowMinimum {
            min: FeeRate::from_sat_per_kwu(min_fee_rate_sat_per_kwu),
            rate: fee_rate,
        },
        Ok(Ok(SpliceBumpOutcome::NegotiationInProgress)) => BumpOnchainReason::BumpInProgress {
            existing: Box::new(payment.clone()),
        },
        Ok(Ok(SpliceBumpOutcome::NotBumpable)) => BumpOnchainReason::NotBumpable {
            existing: Box::new(payment.clone()),
        },
        Ok(Err((Some(stop), _))) => {
            return Err(BumpOnchainError::new(
                id,
                BumpOnchainReason::FailStopped(stop),
            ));
        }
        Ok(Err((None, NodeError::InsufficientFunds))) => {
            BumpOnchainReason::InsufficientFunds { rate: fee_rate }
        }
        Ok(Err((None, source))) => BumpOnchainReason::CannotBumpSplice { fee_rate, source },
    };
    pop_bump_splice_id(&kv, &node, &held, &materialized, send, bump_id, why).await
}

/// `to`, if it is of `network`.
fn on_network(
    to: Address<NetworkUnchecked>,
    network: Network,
) -> Result<Address, OnchainSendReason> {
    to.clone()
        .require_network(ldk_network(network))
        .map_err(|source| OnchainSendReason::OtherNetwork {
            address: Box::new(to),
            network,
            source,
        })
}

impl Wallet {
    /// LDK Node's cached estimate of each priority for a send on chain. It does not block, and
    /// still returns the cached values after a fail-stop.
    pub fn onchain_fee_estimates(&self) -> OnchainFeeEstimates {
        onchain_fee_estimates(&self.node)
    }

    /// The medium one of [`Wallet::onchain_fee_estimates`], rounded up to whole sat/vB.
    pub fn onchain_fee_estimate(&self) -> SatPerVb {
        self.onchain_fee_estimates().medium.sat_per_vb_ceil()
    }

    /// Sends `amount` (an exact amount, fee on top, or [`Amount::All`] for the most the channel
    /// allows or every confirmed, unlocked on-chain coin when there is no channel) to `to`, at the
    /// rate `fee` names, or at its priority's estimate within the configured limit. Returns once
    /// LDK has the splice or has prepared the direct transaction, which is then queued for
    /// broadcast, best-effort.
    ///
    /// `id` is the caller's. To try the same payment again, repeat it under the same `id`; to learn
    /// what became of it, call [`Wallet::onchain_payment`]. A new `id` is a new payment. Every
    /// attempt under one `id` together pays at most once. Once [`Wallet::onchain_payment`] reads a
    /// send as failed, it will not pay unless retried under the same `id`: a new `id` can make
    /// another request, and repeating the same `id` tries again unless a late signature of a losing
    /// round has turned it conflicted.
    ///
    /// Waits up to 10 s while capacity is bought, another splice starts or an earlier request for
    /// the send holds it. A future dropped while capacity is bought or a splice starts sends
    /// nothing; one dropped later leaves the send to go on.
    ///
    /// # Errors
    ///
    /// An error says only why this request did not start a payment, or that its outcome is not
    /// known; it never says anything about the `id` as a whole, or that paying again under a new
    /// `id` is safe.
    ///
    /// The address is of another network, the `id` is of another request or of a send that may
    /// still pay or has, the slot stays taken, the channel is offline, opening or closing, with no
    /// channel listed a closed channel is still unresolved, a splice of the wallet's is unlocked,
    /// the fee rate or the amount is refused, LDK Node refuses the send or has fail-stopped, the
    /// store fails or the runtime shuts down.
    pub async fn send_onchain(
        &self,
        id: OnchainSendId,
        to: Address<NetworkUnchecked>,
        amount: Amount,
        fee: FeeSelection,
        duplicate: DuplicateSend,
    ) -> Result<(Attempt, OnchainPayment), OnchainSendError> {
        let address =
            on_network(to, self.network).map_err(|reason| OnchainSendError::new(id, reason))?;
        let request = Request {
            address,
            amount,
            fee,
        };
        self.sender()
            .send_on(
                &self.runtime,
                &self.splice_slot,
                SLOT_WAIT,
                id,
                request,
                duplicate,
            )
            .await
    }

    /// What [`Wallet::send_onchain`] with these arguments would send and cost if called now. It
    /// reserves nothing and changes nothing, so the send decides again and can answer otherwise.
    /// The fee of an exact amount sent from on-chain coins is the likeliest to differ, as coin
    /// selection can be random.
    ///
    /// It does not wait for the splice slot or for another send.
    ///
    /// # Errors
    ///
    /// Those of [`Wallet::send_onchain`] that are knowable without sending: the address is of
    /// another network, another send to the address for the amount may still confirm and
    /// `duplicate` refuses it, the channel cannot pay now, the fee rate or amount is refused, LDK
    /// Node cannot say or has fail-stopped, the store fails or the runtime shuts down.
    pub async fn preflight_onchain(
        &self,
        to: Address<NetworkUnchecked>,
        amount: Amount,
        fee: FeeSelection,
        duplicate: DuplicateSend,
    ) -> Result<OnchainPreflight, OnchainSendReason> {
        let request = Request {
            address: on_network(to, self.network)?,
            amount,
            fee,
        };
        let Sender {
            kv, limit, node, ..
        } = self.sender();
        self.runtime
            .spawn(preflight(kv, node, limit, request, duplicate))
            .await
            .map_err(OnchainSendReason::Unfinished)?
    }

    /// What [`Wallet::send_onchain`] of `amount` to `to` would send and cost at each priority if
    /// called now, including a priority over the limit. As [`Wallet::preflight_onchain`] it
    /// changes nothing and waits for nothing.
    ///
    /// # Errors
    ///
    /// Those of [`Wallet::preflight_onchain`] that do not depend on the rate. A priority at which
    /// the amount cannot be paid says so in its [`TierQuoteOutcome`].
    pub async fn preflight_onchain_tiers(
        &self,
        to: Address<NetworkUnchecked>,
        amount: Amount,
        duplicate: DuplicateSend,
    ) -> Result<OnchainTierPreflight, OnchainSendReason> {
        let to = on_network(to, self.network)?;
        let Sender {
            kv, limit, node, ..
        } = self.sender();
        self.runtime
            .spawn(preflight_tiers(kv, node, limit, to, amount, duplicate))
            .await
            .map_err(OnchainSendReason::Unfinished)?
    }

    /// The send on chain of `id` as it is now; `None` if there is none.
    ///
    /// To learn what became of a send after an error or disconnect, read it here. Once a send reads
    /// as [`crate::OnchainSendState::Failed`], it will not pay unless retried under the same `id`:
    /// to pay with another request after that, use a new `id` (repeating the same `id` tries again
    /// unless a late signature of a losing round has turned it conflicted).
    ///
    /// # Errors
    ///
    /// The send's record cannot be read, or the runtime shuts down.
    pub async fn onchain_payment(
        &self,
        id: OnchainSendId,
    ) -> Result<Option<OnchainPayment>, OnchainSendError> {
        let Sender { kv, node, .. } = self.sender();
        let task = async move { kv.onchain_payment(id, &oracle(&node)).await };
        self.runtime
            .spawn(task)
            .await
            .map_err(|source| OnchainSendError::new(id, OnchainSendReason::Unfinished(source)))?
            .map_err(|source| OnchainSendError::new(id, OnchainSendReason::Unread(source)))
    }

    /// Fee-bumps a confirming on-chain send under `id` to `fee_rate`.
    ///
    /// For a direct send, prepares, records, and best-effort broadcasts a replacement transaction
    /// without shrinking recipient outputs, returning the updated payment (or the refreshed state
    /// if broadcast was skipped because the send had already resolved). For a splice-out, queues a
    /// channel-only replacement splice with the LSP, persists any newly signed rounds, and returns
    /// the refreshed payment (holding the baseline at the prior confirming txid while still
    /// confirming, or returning a terminal state directly); the replacement transaction or bump
    /// failure arrives via [`crate::WalletEvent::OnchainPaymentConfirming`] or
    /// [`crate::WalletEvent::OnchainPaymentBumpFailed`].
    ///
    /// Waits up to 10 s while capacity is bought, another splice starts, or an earlier request for
    /// the send holds it. A future dropped while waiting for the splice slot bumps nothing; one
    /// dropped later leaves the bump to go on.
    ///
    /// # Errors
    ///
    /// The send does not exist, is not confirming, cannot be bumped, the channel is offline,
    /// unusable, or busy with another splice, no channel is listed while a closed channel is still
    /// unresolved, the fee rate is below the replacement minimum, funds are insufficient, LDK Node
    /// refuses or has fail-stopped, the store fails, or the runtime shuts down. For a splice-out,
    /// a baseline refresh failure (`Lost`, `Unread`, or `Unsettled`) can occur even after LDK
    /// accepted the bump, so the bump may already be in flight.
    pub async fn bump_onchain(
        &self,
        id: OnchainSendId,
        fee_rate: SatPerKvb,
    ) -> Result<OnchainPayment, BumpOnchainError> {
        let bumper = Bumper {
            activity: self.activity.clone(),
            detached: self.detached.clone(),
            kv: self.kv.clone(),
            node: LspNode {
                node: Arc::clone(&self.node),
                lsp: self.lsp,
            },
        };
        bumper
            .bump_on(&self.runtime, &self.splice_slot, SLOT_WAIT, id, fee_rate)
            .await
    }

    fn sender(&self) -> Sender<LspNode> {
        Sender {
            activity: self.activity.clone(),
            detached: self.detached.clone(),
            kv: self.kv.clone(),
            limit: self.max_onchain_send_fee_rate,
            node: LspNode {
                node: Arc::clone(&self.node),
                lsp: self.lsp,
            },
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use crate::kv::signed;
    use std::future::poll_fn;
    use std::pin::pin;
    use std::sync::{Mutex, MutexGuard, PoisonError, mpsc};
    use std::task::Poll;

    use tender_core::amount::Msat;
    use tender_core::onchain_send::{LeftOut, NamedRate, SignedState};
    use tender_ldk_engine::bitcoin::BlockHash;
    use tender_ldk_engine::bitcoin::hashes::Hash as _;
    use tender_ldk_engine::lightning::ln::channel_state::{
        ChannelShutdownState, SpliceCandidateStatus,
    };
    use tender_ldk_engine::lightning::ln::channelmanager::PaymentId;
    use tender_ldk_engine::lightning::util::persist::KVStoreSync;
    use tender_ldk_engine::payment::OnchainTxStatus;
    use tender_ldk_engine::{Event, UserChannelId};

    use super::*;
    use crate::kv::Memory;
    use crate::onchain_sends::tests::{
        ESTIMATE, ID, Ldk, begin_unasked, block_on, candidate, channel, hear, interleaved,
        keeping_failed, negotiated, patience, read, repair_by, request, round, signed_event, store,
    };
    use crate::onchain_sends::{
        Attempt, AttemptKind, OnchainSend, OnchainSendEvent, OnchainSendFailure, OnchainSendState,
        PreparedState, Recorded,
    };
    use crate::pay::Attempt as SendAttempt;
    use crate::slot::Starts;
    use crate::splice_in::tests::usable_channel;
    use tender_ldk_engine::SpliceOutRoundState::{Dead, Signed, Undecided};

    /// What LDK does when it is asked for a splice.
    #[derive(Clone, Copy, Debug)]
    pub(crate) enum Answer {
        Panics,
        Refuses(NodeError),
        Takes,
        TakesAndPanics,
        TakesAndRefuses,
    }

    /// What LDK Node does when it is asked to prepare a direct send.
    #[derive(Clone, Copy, Debug)]
    enum DirectAnswer {
        Panics,
        Prepares(PreparedOnchainTx),
        PreparesAndPanics(PreparedOnchainTx),
        Refuses(NodeError),
    }

    /// What LDK Node does when it is asked to prepare a direct bump.
    #[derive(Clone, Copy, Debug)]
    enum DirectBumpAnswer {
        ConfirmsAndRefuses(Txid, NodeError),
        Panics,
        Prepared(PreparedOnchainTx),
        PreparedAndPanics(PreparedOnchainTx),
        Refuses(NodeError),
        TooLow(u64),
    }

    /// What LDK Node does when it is asked to bump a splice-out.
    #[derive(Clone, Debug)]
    enum SpliceBumpAnswer {
        Bumped,
        FeeRateTooLow(u64),
        NegotiationInProgress,
        NotBumpable,
        Panics,
        Refuses(NodeError),
        TakesAndRefuses,
    }

    type BumpEffect = Box<dyn FnOnce(&mut Ldk, UserSpliceId) + Send>;
    type ViewEffect = Box<dyn FnMut(&mut Ldk, &SendQuery) + Send>;

    pub(crate) struct Fake {
        pub(crate) answer: Answer,
        asked: Vec<(SpliceOut, UserSpliceId)>,
        bump_answer: SpliceBumpAnswer,
        bump_asked: Vec<(ChannelTarget, Vec<UserSpliceId>, FeeRate, UserSpliceId)>,
        /// Mutates `ldk` when `bump_splice_out_fee` runs, simulating concurrent round signing.
        on_bump: Option<BumpEffect>,
        /// Mutates `ldk` before `send_view` reads it, simulating transitions between reads.
        on_view: Option<ViewEffect>,
        /// Error returned by the next `send_view` call after `bump_splice_out_fee` ran.
        view_error_after_bump: Option<NodeError>,
        direct_answer: DirectAnswer,
        direct_asked: Vec<(OnchainOperationId, DirectSend)>,
        direct_broadcasts: Vec<OnchainOperationId>,
        direct_broadcast_outcome: Option<PreparedBroadcastOutcome>,
        direct_bump_answer: DirectBumpAnswer,
        direct_bump_asked: Vec<(OnchainOperationId, Vec<Txid>, FeeRate, Option<u32>)>,
        direct_bump_recipients: Vec<(Address, Sat)>,
        direct_confirm_on_broadcast: Option<Txid>,
        /// The medium estimate, and every priority's unless `low` or `high` says otherwise.
        estimate: FeeRate,
        low: Option<FeeRate>,
        high: Option<FeeRate>,
        /// Told of a splice LDK is asked for, and waited for before it answers.
        gate: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
        fail_stop: Option<FailStop>,
        has_unresolved_close: bool,
        ldk: Ldk,
        max: Result<u64, NodeError>,
        max_asked: Vec<FeeRate>,
        max_direct: Result<u64, NodeError>,
        /// The fee estimated for spending every coin, and for an exact amount of them.
        direct_all_fee: u64,
        direct_fee: Result<u64, NodeError>,
        direct_fee_asked: Vec<(Sat, FeeRate)>,
        splice_fee: u64,
        /// Why the node fail-stops once it answers with an error.
        stops_with: Option<FailStop>,
        unspent: Vec<Unspent>,
    }

    /// LDK Node, with its channels and what it says of the splices in `ldk`.
    #[derive(Clone)]
    pub(crate) struct FakeNode(Arc<Mutex<Fake>>);

    fn direct_prepared(
        byte: u8,
        amount_sats: u64,
        fee_sats: u64,
        rate: FeeRate,
    ) -> PreparedOnchainTx {
        PreparedOnchainTx {
            txid: Txid::from_byte_array([byte; 32]),
            amount_sats,
            fee_sats,
            feerate_sat_per_kwu: rate.sat_per_kwu(),
        }
    }

    impl FakeNode {
        pub(crate) fn over(ldk: Ldk) -> Self {
            Self(Arc::new(Mutex::new(Fake {
                answer: Answer::Takes,
                asked: Vec::new(),
                bump_answer: SpliceBumpAnswer::Bumped,
                bump_asked: Vec::new(),
                on_bump: None,
                on_view: None,
                view_error_after_bump: None,
                direct_answer: DirectAnswer::Prepares(direct_prepared(7, 50_000, 700, ESTIMATE)),
                direct_asked: Vec::new(),
                direct_broadcasts: Vec::new(),
                direct_broadcast_outcome: None,
                direct_bump_answer: DirectBumpAnswer::Prepared(direct_prepared(
                    9, 50_000, 1_400, ESTIMATE,
                )),
                direct_bump_asked: Vec::new(),
                direct_bump_recipients: Vec::new(),
                direct_confirm_on_broadcast: None,
                estimate: ESTIMATE,
                low: None,
                high: None,
                gate: None,
                fail_stop: None,
                has_unresolved_close: false,
                ldk,
                max: Ok(50_000),
                max_asked: Vec::new(),
                max_direct: Ok(0),
                direct_all_fee: 700,
                direct_fee: Ok(450),
                direct_fee_asked: Vec::new(),
                splice_fee: 321,
                stops_with: None,
                unspent: Vec::new(),
            })))
        }

        fn usable() -> Self {
            Self::over(Ldk {
                channels: vec![usable_channel()],
                ..Ldk::default()
            })
        }

        fn direct(unspent: Vec<Unspent>, max_direct: u64) -> Self {
            let node = Self::over(Ldk::default());
            node.set(|fake| {
                fake.unspent = unspent;
                fake.max_direct = Ok(max_direct);
            });
            node
        }

        fn fake(&self) -> MutexGuard<'_, Fake> {
            self.0.lock().unwrap_or_else(PoisonError::into_inner)
        }

        pub(crate) fn set(&self, change: impl FnOnce(&mut Fake)) {
            change(&mut self.fake());
        }

        /// The splices LDK was asked for.
        pub(crate) fn asked(&self) -> Vec<(SpliceOut, UserSpliceId)> {
            self.fake().asked.clone()
        }

        fn ldk(&self) -> Ldk {
            self.fake().ldk.clone()
        }
    }

    impl SpliceOutNode for FakeNode {
        fn channels(&self) -> Vec<ChannelDetails> {
            self.fake().ldk.channels.clone()
        }

        fn estimates(&self) -> OnchainFeeEstimates {
            let fake = self.fake();
            OnchainFeeEstimates {
                low: fake.low.unwrap_or(fake.estimate).sat_per_kvb(),
                medium: fake.estimate.sat_per_kvb(),
                high: fake.high.unwrap_or(fake.estimate).sat_per_kvb(),
            }
        }

        fn fail_stop(&self) -> Option<FailStop> {
            self.fake().fail_stop.clone()
        }

        fn has_round(&self, user_splice_id: UserSpliceId) -> bool {
            self.fake()
                .ldk
                .rounds
                .iter()
                .any(|(splice, _)| *splice == user_splice_id)
        }

        fn is_splice_request_pending(&self, user_splice_id: UserSpliceId) -> bool {
            self.fake().ldk.pending.contains(&user_splice_id)
        }

        fn has_unresolved_close(&self) -> bool {
            self.fake().has_unresolved_close
        }

        fn estimate_direct_all(
            &self,
            to: &Address,
            rate: FeeRate,
        ) -> Result<OnchainSendEstimate, NodeError> {
            let amount = self.max_direct(to, rate)?;
            Ok(OnchainSendEstimate {
                amount_sats: amount.0,
                fee_sats: self.fake().direct_all_fee,
            })
        }

        fn estimate_direct_fee(
            &self,
            _to: &Address,
            amount: Sat,
            rate: FeeRate,
        ) -> Result<Sat, NodeError> {
            let mut fake = self.fake();
            fake.direct_fee_asked.push((amount, rate));
            if fake.direct_fee.is_err() {
                fake.fail_stop = fake.stops_with.take();
            }
            fake.direct_fee.map(Sat)
        }

        fn estimate_splice_out(
            &self,
            target: ChannelTarget,
            to: &Address,
            rate: FeeRate,
        ) -> Result<OnchainSendEstimate, NodeError> {
            let amount = self.max_splice_out(target, to, rate)?;
            Ok(OnchainSendEstimate {
                amount_sats: amount.0,
                fee_sats: self.fake().splice_fee,
            })
        }

        fn max_direct(&self, _to: &Address, rate: FeeRate) -> Result<Sat, NodeError> {
            let mut fake = self.fake();
            fake.max_asked.push(rate);
            if fake.max_direct.is_err() {
                fake.fail_stop = fake.stops_with.take();
            }
            fake.max_direct.map(Sat)
        }

        fn max_splice_out(
            &self,
            _target: ChannelTarget,
            _to: &Address,
            rate: FeeRate,
        ) -> Result<Sat, NodeError> {
            let mut fake = self.fake();
            fake.max_asked.push(rate);
            if fake.max.is_err() {
                fake.fail_stop = fake.stops_with.take();
            }
            fake.max.map(Sat)
        }

        fn prepare_direct(
            &self,
            op_id: OnchainOperationId,
            send: &DirectSend,
        ) -> Result<PreparedOnchainTx, NodeError> {
            let mut fake = self.fake();
            fake.direct_asked.push((op_id, send.clone()));
            match fake.direct_answer {
                DirectAnswer::Panics => {
                    fake.fail_stop = fake.stops_with.take();
                    panic!("direct send prepare panicked");
                }
                DirectAnswer::Prepares(prepared) => {
                    fake.ldk
                        .prepared
                        .insert(op_id, Ok(PreparedState::Found(prepared)));
                    Ok(prepared)
                }
                DirectAnswer::PreparesAndPanics(prepared) => {
                    fake.ldk
                        .prepared
                        .insert(op_id, Ok(PreparedState::Found(prepared)));
                    panic!("direct send prepare panicked after persisting");
                }
                DirectAnswer::Refuses(error) => {
                    fake.fail_stop = fake.stops_with.take();
                    Err(error)
                }
            }
        }

        fn prepare_bump_direct(
            &self,
            op_id: OnchainOperationId,
            replaces_txids: Vec<Txid>,
            recipient: &Address,
            recipient_amount: Sat,
            fee_rate: FeeRate,
            min_confirmations: Option<u32>,
        ) -> Result<DirectBumpOutcome, NodeError> {
            let mut fake = self.fake();
            fake.direct_bump_recipients
                .push((recipient.clone(), recipient_amount));
            fake.direct_bump_asked
                .push((op_id, replaces_txids, fee_rate, min_confirmations));
            match fake.direct_bump_answer {
                DirectBumpAnswer::ConfirmsAndRefuses(txid, error) => {
                    fake.ldk.tx_statuses.insert(
                        txid,
                        OnchainTxStatus::Confirmed {
                            height: 100,
                            block_hash: BlockHash::all_zeros(),
                            confirmations: 1,
                        },
                    );
                    Err(error)
                }
                DirectBumpAnswer::Panics => {
                    fake.fail_stop = fake.stops_with.take();
                    panic!("direct bump prepare panicked");
                }
                DirectBumpAnswer::Prepared(prepared) => {
                    fake.ldk
                        .prepared
                        .insert(op_id, Ok(PreparedState::Found(prepared)));
                    Ok(DirectBumpOutcome::Prepared(prepared))
                }
                DirectBumpAnswer::PreparedAndPanics(prepared) => {
                    fake.ldk
                        .prepared
                        .insert(op_id, Ok(PreparedState::Found(prepared)));
                    panic!("direct bump prepare panicked after persisting");
                }
                DirectBumpAnswer::Refuses(error) => {
                    fake.fail_stop = fake.stops_with.take();
                    Err(error)
                }
                DirectBumpAnswer::TooLow(min_fee_rate_sat_per_kwu) => {
                    Ok(DirectBumpOutcome::FeeRateTooLow {
                        min_fee_rate_sat_per_kwu,
                    })
                }
            }
        }

        fn bump_splice_out_fee(
            &self,
            target: ChannelTarget,
            expected_prior_ids: Vec<UserSpliceId>,
            fee_rate: FeeRate,
            user_splice_id: UserSpliceId,
        ) -> Result<SpliceBumpOutcome, NodeError> {
            let mut fake = self.fake();
            fake.bump_asked
                .push((target, expected_prior_ids, fee_rate, user_splice_id));
            if let Some(effect) = fake.on_bump.take() {
                effect(&mut fake.ldk, user_splice_id);
            }
            let answer = fake.bump_answer.clone();
            match answer {
                SpliceBumpAnswer::Bumped => {
                    let taken =
                        candidate(user_splice_id, SpliceCandidateStatus::WaitingOnQuiescence);
                    fake.ldk.pending.push(user_splice_id);
                    Ok(SpliceBumpOutcome::Bumped(taken.contribution.unwrap()))
                }
                SpliceBumpAnswer::FeeRateTooLow(min_fee_rate_sat_per_kwu) => {
                    Ok(SpliceBumpOutcome::FeeRateTooLow {
                        min_fee_rate_sat_per_kwu,
                    })
                }
                SpliceBumpAnswer::NegotiationInProgress => {
                    Ok(SpliceBumpOutcome::NegotiationInProgress)
                }
                SpliceBumpAnswer::NotBumpable => Ok(SpliceBumpOutcome::NotBumpable),
                SpliceBumpAnswer::Panics => {
                    fake.fail_stop = fake.stops_with.take();
                    panic!("splice bump panicked");
                }
                SpliceBumpAnswer::Refuses(error) => {
                    fake.fail_stop = fake.stops_with.take();
                    Err(error)
                }
                SpliceBumpAnswer::TakesAndRefuses => {
                    fake.ldk.pending.push(user_splice_id);
                    Err(NodeError::ChannelSplicingFailed)
                }
            }
        }

        fn splice_out(
            &self,
            splice: &SpliceOut,
            user_splice_id: UserSpliceId,
        ) -> Result<SpliceContribution, NodeError> {
            let gate = {
                let mut fake = self.fake();
                fake.asked.push((splice.clone(), user_splice_id));
                fake.gate.take()
            };
            if let Some((reached, opened)) = gate {
                reached.send(()).unwrap();
                opened.recv().unwrap();
            }
            let mut fake = self.fake();
            let answer = fake.answer;
            let taken = candidate(user_splice_id, SpliceCandidateStatus::WaitingOnQuiescence);
            if matches!(
                answer,
                Answer::Takes | Answer::TakesAndPanics | Answer::TakesAndRefuses
            ) {
                fake.ldk.pending.push(user_splice_id);
                fake.ldk.channels = vec![channel(vec![taken.clone()])];
            }
            match answer {
                Answer::Panics | Answer::TakesAndPanics => panic!("LDK's answer is lost"),
                Answer::Refuses(error) => {
                    fake.fail_stop = fake.stops_with.take();
                    Err(error)
                }
                Answer::Takes => Ok(taken.contribution.unwrap()),
                Answer::TakesAndRefuses => Err(NodeError::ChannelSplicingFailed),
            }
        }

        fn send_view(&self, id: OnchainSendId, query: SendQuery) -> Result<SendView, SettleError> {
            let mut fake = self.fake();
            if !fake.bump_asked.is_empty()
                && let Some(source) = fake.view_error_after_bump.take()
            {
                return Err(SettleError::Prepared {
                    id,
                    version: 0,
                    source,
                });
            }
            if let Some(mut effect) = fake.on_view.take() {
                effect(&mut fake.ldk, &query);
                fake.on_view = Some(effect);
            }
            fake.ldk.view(id, &query, fake.fail_stop.is_some())
        }

        fn broadcast_prepared(
            &self,
            _id: OnchainSendId,
            op_id: OnchainOperationId,
        ) -> Option<PreparedBroadcastOutcome> {
            let mut fake = self.fake();
            fake.direct_broadcasts.push(op_id);
            if let Some(txid) = fake.direct_confirm_on_broadcast.take() {
                fake.ldk.tx_statuses.insert(
                    txid,
                    OnchainTxStatus::Confirmed {
                        height: 100,
                        block_hash: BlockHash::all_zeros(),
                        confirmations: 1,
                    },
                );
            }
            Some(
                fake.direct_broadcast_outcome
                    .unwrap_or(PreparedBroadcastOutcome::Broadcast {
                        txid: Txid::from_byte_array([9; 32]),
                    }),
            )
        }

        fn unspent(&self) -> Vec<Unspent> {
            self.fake().unspent.clone()
        }
    }

    fn sender(kv: &KvStore, node: &FakeNode) -> Sender<FakeNode> {
        Sender {
            activity: ActivityStore::new(kv.clone()),
            detached: DetachedTasks::default(),
            kv: kv.clone(),
            limit: MaxOnchainSendFeeRate::default(),
            node: node.clone(),
        }
    }

    /// Makes the send with the splice slot free.
    pub(crate) async fn make(
        kv: &KvStore,
        node: &FakeNode,
        id: OnchainSendId,
        request: Request,
    ) -> Result<OnchainPayment, OnchainSendError> {
        make_with(kv, node, id, request, DuplicateSend::Refuse)
            .await
            .map(|(_, payment)| payment)
    }

    async fn make_with(
        kv: &KvStore,
        node: &FakeNode,
        id: OnchainSendId,
        request: Request,
        duplicate: DuplicateSend,
    ) -> Result<(SendAttempt, OnchainPayment), OnchainSendError> {
        let starting = SpliceSlot::default().start().await;
        sender(kv, node)
            .send(starting, id, request, duplicate, patience())
            .await
    }

    const WAIT: Duration = Duration::from_secs(60);

    async fn send_on(
        kv: &KvStore,
        node: &FakeNode,
        slot: &SpliceSlot,
        id: OnchainSendId,
        request: Request,
    ) -> Result<OnchainPayment, OnchainSendError> {
        sender(kv, node)
            .send_on(
                &Handle::current(),
                slot,
                WAIT,
                id,
                request,
                DuplicateSend::Refuse,
            )
            .await
            .map(|(_, payment)| payment)
    }

    fn exactly(sats: u64) -> Amount {
        Amount::Exact(Msat::from(Sat(sats)).try_into().unwrap())
    }

    fn named(sat_per_vb: u64) -> NamedRate {
        NamedRate {
            rate: SatPerKvb::new(sat_per_vb.saturating_mul(1_000)).unwrap(),
            below_estimate: false,
        }
    }

    /// The request as it was, at another rate.
    fn other() -> Request {
        Request {
            fee: FeeSelection::Custom(named(3)),
            ..request()
        }
    }

    fn other_amount() -> Request {
        Request {
            amount: exactly(40_000),
            ..request()
        }
    }

    fn splicing(status: SpliceCandidateStatus) -> ChannelDetails {
        channel(vec![candidate(UserSpliceId(9), status)])
    }

    fn offline() -> ChannelDetails {
        ChannelDetails {
            is_usable: false,
            ..usable_channel()
        }
    }

    fn opening() -> ChannelDetails {
        ChannelDetails {
            is_channel_ready: false,
            ..offline()
        }
    }

    fn close(channel: ChannelDetails) -> ChannelDetails {
        ChannelDetails {
            channel_shutdown_state: Some(ChannelShutdownState::ShutdownInitiated),
            ..channel
        }
    }

    #[test]
    fn a_send_tells_no_channel_an_offline_an_unusable_and_a_splicing_one_apart() {
        let usable = SendChannel::Usable(ChannelTarget {
            user_channel_id: UserChannelId(42),
            counterparty_node_id: usable_channel().counterparty.node_id,
        });
        let queued = SendChannel::Splicing(UnlockedSplice::Negotiating);
        let waiting = || splicing(SpliceCandidateStatus::WaitingOnQuiescence);
        let unusable = SendChannel::Unusable;
        for (channels, expected) in [
            (vec![], SendChannel::None),
            (vec![usable_channel()], usable),
            (vec![offline()], SendChannel::Offline),
            (vec![opening()], unusable),
            (vec![close(usable_channel())], unusable),
            (vec![waiting()], queued),
            (
                vec![ChannelDetails {
                    is_usable: false,
                    ..waiting()
                }],
                queued,
            ),
            (vec![close(waiting())], unusable),
            (vec![close(offline()), usable_channel()], usable),
            (vec![opening(), offline()], SendChannel::Offline),
            (vec![usable_channel(), waiting()], queued),
        ] {
            assert_eq!(
                SendChannel::of(&channels, false, false),
                expected,
                "{channels:?}"
            );
        }
        assert_eq!(
            SendChannel::of(&[usable_channel()], true, false),
            SendChannel::Splicing(UnlockedSplice::Negotiating)
        );
        assert_eq!(SendChannel::of(&[], true, false), SendChannel::None);
        assert_eq!(SendChannel::of(&[], false, true), SendChannel::Closing);
        assert_eq!(
            SendChannel::of(&[offline()], true, false),
            SendChannel::Offline
        );
        assert_eq!(
            SendChannel::of(&[opening()], true, false),
            SendChannel::Unusable
        );
    }

    #[test]
    fn a_send_hands_ldk_the_amount_the_address_and_its_bid_and_is_then_on_record() {
        let bids = [
            (FeeSelection::default(), ESTIMATE),
            (
                FeeSelection::Custom(named(3)),
                FeeRate::from_sat_per_kwu(750),
            ),
            (
                FeeSelection::Custom(named(1_000)),
                FeeRate::from_sat_per_kwu(250_000),
            ),
        ];
        for (fee, bid) in bids {
            let (_, kv) = store();
            let node = FakeNode::usable();
            let asked = Request { fee, ..request() };
            let payment = block_on(make(&kv, &node, ID, asked.clone())).unwrap();
            let [(splice, user_splice_id)] = node.asked().try_into().unwrap();
            assert_eq!(
                splice,
                SpliceOut {
                    target: (&usable_channel()).into(),
                    to: asked.address.clone(),
                    amount: asked.amount,
                    rate: bid,
                }
            );
            assert_eq!(node.fake().max_asked, [bid]);
            let recorded = read(&kv, ID);
            assert_eq!(
                recorded,
                OnchainSend {
                    request: asked.clone(),
                    attempt: Attempt {
                        estimate: ESTIMATE,
                        kind: AttemptKind::SpliceOut(user_splice_id),
                        built: recorded.attempt.built,
                    },
                    next_direct_version: 0,
                    replaced: Vec::new(),
                    recorded: Recorded::Negotiating,
                }
            );
            assert_eq!(recorded.attempt.built.unwrap().amount, Sat(50_000));
            assert_eq!(payment.built_amount, Some(Sat(50_000)));
            assert_eq!(payment.rate.fee_rate(), bid);
            assert_eq!(
                (payment.id, &payment.address, payment.amount),
                (ID, &asked.address, asked.amount)
            );
            assert_eq!(payment.state, OnchainSendState::Negotiating);
            let shown = block_on(kv.onchain_payment(ID, &oracle(&node))).unwrap();
            assert_eq!(shown, Some(payment));
        }
        let (_, kv) = store();
        let none = block_on(kv.onchain_payment(ID, &oracle(&FakeNode::usable())));
        assert_eq!(none.unwrap(), None);
    }

    /// Makes `request` on a new store and returns why it is refused, having recorded nothing and
    /// asked LDK for no splice.
    fn refused(node: &FakeNode, request: Request) -> OnchainSendError {
        let (_, kv) = store();
        let refused = block_on(make(&kv, node, ID, request)).unwrap_err();
        assert_eq!(block_on(kv.onchain_send(ID)).unwrap(), None, "{refused}");
        assert!(node.asked().is_empty(), "{refused}");
        refused
    }

    #[test]
    fn a_send_records_its_priority_estimate_or_for_a_named_rate_the_medium_one() {
        let low = FeeRate::from_sat_per_kwu(25);
        let high = FeeRate::from_sat_per_kwu(900);
        for (fee, estimate) in [
            (FeeSelection::Priority(FeePriority::High), high),
            (FeeSelection::Priority(FeePriority::Low), low),
            (FeeSelection::Priority(FeePriority::Medium), ESTIMATE),
            (FeeSelection::Custom(named(3)), ESTIMATE),
        ] {
            let (_, kv) = store();
            let node = FakeNode::usable();
            node.set(|fake| {
                fake.low = Some(low);
                fake.high = Some(high);
            });
            let payment = block_on(make(&kv, &node, ID, Request { fee, ..request() })).unwrap();
            assert_eq!(read(&kv, ID).attempt.estimate, estimate, "{fee:?}");
            assert_eq!(payment.estimate, estimate, "{fee:?}");
        }
    }

    #[test]
    fn a_send_the_channel_cannot_make_now_is_refused_and_records_nothing() {
        let with = |channels: Vec<ChannelDetails>| {
            FakeNode::over(Ldk {
                channels,
                ..Ldk::default()
            })
        };
        let none = refused(&with(vec![]), request());
        assert!(matches!(
            none.reason(),
            OnchainSendReason::Refused(Refused::OverMaximum { max: Sat(0), .. })
        ));
        assert_eq!(none.kind(), ErrorKind::Rule);
        let unresolved = with(vec![]);
        unresolved.set(|fake| fake.has_unresolved_close = true);
        let closing_refused = refused(&unresolved, request());
        assert!(matches!(
            closing_refused.reason(),
            OnchainSendReason::Refused(Refused::CloseUnresolved)
        ));
        assert_eq!(closing_refused.kind(), ErrorKind::Transient);
        let away = refused(&with(vec![offline()]), request());
        assert!(matches!(away.reason(), OnchainSendReason::Offline));
        assert_eq!(away.kind(), ErrorKind::Transient);
        let unusable = refused(&with(vec![opening()]), request());
        assert!(matches!(
            unusable.reason(),
            OnchainSendReason::Refused(Refused::ChannelUnusable)
        ));
        assert_eq!(unusable.kind(), ErrorKind::Transient);
        for status in [SpliceCandidateStatus::WaitingOnQuiescence, negotiated(7)] {
            let splicing = splicing(status);
            let expected = unlocked_splice(&splicing).unwrap();
            let unlocked = refused(&with(vec![splicing]), request());
            assert!(matches!(
                unlocked.reason(),
                OnchainSendReason::Refused(Refused::SpliceUnlocked(splice)) if *splice == expected
            ));
            assert_eq!(unlocked.kind(), ErrorKind::State);
        }
    }

    #[test]
    fn a_send_whose_rate_or_amount_is_refused_records_nothing() {
        let dear = FakeNode::usable();
        dear.set(|fake| fake.estimate = FeeRate::from_sat_per_kwu(3_751));
        let over = refused(&dear, request());
        assert!(matches!(
            over.reason(),
            OnchainSendReason::Rate(RateRefused::OverLimit { .. })
        ));
        let below = refused(
            &FakeNode::usable(),
            Request {
                fee: FeeSelection::Custom(named(1)),
                ..request()
            },
        );
        assert!(matches!(
            below.reason(),
            OnchainSendReason::Rate(RateRefused::BelowEstimate { .. })
        ));
        let dust = refused(
            &FakeNode::usable(),
            Request {
                amount: exactly(293),
                ..request()
            },
        );
        assert!(matches!(
            dust.reason(),
            OnchainSendReason::Refused(Refused::BelowDust {
                limit: Sat(294),
                ..
            })
        ));
        for error in [over, below, dust] {
            assert_eq!(error.kind(), ErrorKind::Rule, "{error}");
        }
    }

    #[test]
    fn sending_all_splices_out_max_and_reports_the_built_amount_at_once() {
        let (_, kv) = store();
        let node = FakeNode::usable();
        let asked = Request {
            amount: Amount::All,
            ..request()
        };
        let payment = block_on(make(&kv, &node, ID, asked.clone())).unwrap();
        let [(splice, user_splice_id)] = node.asked().try_into().unwrap();
        assert_eq!(
            splice,
            SpliceOut {
                target: (&usable_channel()).into(),
                to: asked.address.clone(),
                amount: Amount::All,
                rate: ESTIMATE,
            }
        );
        assert_eq!(payment.amount, Amount::All);
        assert_eq!(payment.built_amount, Some(Sat(50_000)));
        assert_eq!(
            read(&kv, ID).current_user_splice_id_for_test(),
            Some(user_splice_id)
        );
        let shown = block_on(kv.onchain_payment(ID, &oracle(&node))).unwrap();
        assert_eq!(shown, Some(payment));

        let (_, refused_kv) = store();
        let refusing = FakeNode::usable();
        refusing.set(|fake| fake.answer = Answer::Refuses(NodeError::ChannelSplicingFailed));
        let err = block_on(make(&refused_kv, &refusing, ID, asked)).unwrap_err();
        assert!(
            matches!(
                err.reason(),
                OnchainSendReason::SpliceRefused {
                    amount: Amount::All,
                    ..
                }
            ),
            "{err}"
        );
        assert!(err.to_string().contains("splice all out at"), "{err}");
    }

    #[test]
    fn sending_all_with_nothing_left_is_refused_and_records_nothing() {
        for max in [Ok(0), Ok(293), Err(NodeError::InsufficientFunds)] {
            let node = FakeNode::usable();
            node.set(|fake| fake.max = max);
            let error = refused(
                &node,
                Request {
                    amount: Amount::All,
                    ..request()
                },
            );
            assert!(
                matches!(
                    error.reason(),
                    OnchainSendReason::Refused(Refused::NothingToSend { .. })
                ),
                "{max:?}: {error}"
            );
            assert_eq!(error.kind(), ErrorKind::Rule, "{max:?}: {error}");
        }
    }

    #[test]
    fn duplicate_all_send_to_same_address_is_refused_until_overridden() {
        const FIRST_ID: OnchainSendId = OnchainSendId([0x11; 32]);
        const SECOND_ID: OnchainSendId = OnchainSendId([0x22; 32]);

        let (_, kv) = store();
        let node = FakeNode::usable();
        let all = Request {
            amount: Amount::All,
            ..request()
        };
        block_on(make_with(
            &kv,
            &node,
            FIRST_ID,
            all.clone(),
            DuplicateSend::Refuse,
        ))
        .unwrap();

        let duplicate = block_on(make_with(
            &kv,
            &node,
            SECOND_ID,
            all.clone(),
            DuplicateSend::Refuse,
        ))
        .unwrap_err();
        assert_eq!(duplicate.kind(), ErrorKind::State);
        assert!(matches!(
            duplicate.reason(),
            OnchainSendReason::DuplicateInFlight { existing }
                if existing.id == FIRST_ID
                    && existing.amount == Amount::All
                    && existing.built_amount == Some(Sat(50_000))
        ));

        let (_, first_splice) = node.asked()[0].clone();
        node.set(|fake| {
            fake.ldk.channels = vec![usable_channel()];
            fake.ldk.pending.clear();
            fake.ldk.rounds = vec![(first_splice, round(7, Signed))];
        });
        hear(&kv, &node.ldk(), &signed_event(Some(first_splice), 7)).unwrap();

        let exact = block_on(make_with(
            &kv,
            &node,
            SECOND_ID,
            request(),
            DuplicateSend::Refuse,
        ));
        assert!(exact.is_ok(), "{exact:?}");

        let third_id = OnchainSendId([0x33; 32]);
        let (_, second_splice) = node.asked()[1].clone();
        node.set(|fake| {
            fake.ldk.channels = vec![usable_channel()];
            fake.ldk.pending.clear();
            fake.ldk.rounds = vec![
                (first_splice, round(7, Signed)),
                (second_splice, round(8, Signed)),
            ];
        });
        hear(&kv, &node.ldk(), &signed_event(Some(second_splice), 8)).unwrap();
        let refused_third = block_on(make_with(
            &kv,
            &node,
            third_id,
            all.clone(),
            DuplicateSend::Refuse,
        ))
        .unwrap_err();
        assert!(matches!(
            refused_third.reason(),
            OnchainSendReason::DuplicateInFlight { existing } if existing.id == FIRST_ID
        ));
        let allowed = block_on(make_with(&kv, &node, third_id, all, DuplicateSend::Allow));
        assert!(allowed.is_ok(), "{allowed:?}");
    }

    #[test]
    fn a_channel_that_cannot_pay_the_fee_sends_at_most_zero_and_any_other_error_is_no_maximum() {
        let over = |max: Result<u64, NodeError>, fee, expected: u64| {
            let node = FakeNode::usable();
            node.set(|fake| fake.max = max);
            let error = refused(&node, Request { fee, ..request() });
            assert_eq!(error.kind(), ErrorKind::Rule);
            let reason = error.into_reason();
            let OnchainSendReason::Refused(Refused::OverMaximum { max, left_out, .. }) = reason
            else {
                panic!("{reason:?}");
            };
            assert_eq!(max, Sat(expected));
            let nothing = LeftOut {
                locked: Sat(0),
                unconfirmed: Sat(0),
            };
            assert_eq!(left_out, nothing);
            node.fake().max_asked.len()
        };
        assert_eq!(over(Ok(49_999), FeeSelection::default(), 49_999), 1);
        assert_eq!(
            over(
                Err(NodeError::InsufficientFunds),
                FeeSelection::default(),
                0
            ),
            1
        );
        // 2^32 sat/kWu is 17,179,869.184 sat/vB: LDK is not asked about what it cannot bid.
        assert_eq!(
            over(Ok(50_000), FeeSelection::Custom(named(17_179_870)), 0),
            0
        );
        assert_eq!(
            over(Ok(50_000), FeeSelection::Custom(named(u64::MAX)), 0),
            0
        );
        assert_eq!(
            over(Ok(49_999), FeeSelection::Custom(named(17_179_869)), 49_999),
            1
        );

        for error in [NodeError::ChannelSplicingFailed, NodeError::NotRunning] {
            let node = FakeNode::usable();
            node.set(|fake| fake.max = Err(error));
            let refused = refused(&node, request());
            assert!(matches!(
                refused.reason(),
                OnchainSendReason::CannotSplice { source, .. } if *source == error
            ));
            assert_eq!(refused.kind(), ErrorKind::Transient);
        }
    }

    #[test]
    fn a_splice_ldk_refuses_fails_the_send_at_once_and_repeating_it_tries_again() {
        let (_, kv) = store();
        let node = FakeNode::usable();
        let error = NodeError::ChannelSplicingFailed;
        node.set(|fake| fake.answer = Answer::Refuses(error));
        for tried in 1..=2 {
            let refused = block_on(make(&kv, &node, ID, request())).unwrap_err();
            assert!(matches!(
                refused.reason(),
                OnchainSendReason::SpliceRefused { source, .. } if *source == error
            ));
            assert_eq!(refused.kind(), ErrorKind::Transient);
            assert_eq!(
                read(&kv, ID).recorded,
                Recorded::Failed(OnchainSendFailure::Refused)
            );
            assert_eq!(node.asked().len(), tried);
        }
        node.set(|fake| fake.answer = Answer::Takes);
        assert!(block_on(make(&kv, &node, ID, request())).is_ok());
        let ids: Vec<_> = node.asked().into_iter().map(|(_, id)| id).collect();
        let retried = read(&kv, ID);
        assert_eq!(retried.replaced, ids[..2]);
        assert_eq!(retried.current_user_splice_id_for_test(), Some(ids[2]));
    }

    #[test]
    fn an_answer_that_is_lost_is_no_refusal_and_the_send_is_as_ldk_has_it() {
        let (_, kv) = store();
        let node = FakeNode::usable();
        node.set(|fake| fake.answer = Answer::Panics);
        let lost = block_on(make(&kv, &node, ID, request())).unwrap_err();
        assert!(
            matches!(lost.reason(), OnchainSendReason::Lost(_)),
            "{lost:?}"
        );
        assert_eq!(
            read(&kv, ID).recorded,
            Recorded::Failed(OnchainSendFailure::Interrupted)
        );

        for answer in [Answer::TakesAndPanics, Answer::TakesAndRefuses] {
            let (_, kv) = store();
            let node = FakeNode::usable();
            node.set(|fake| fake.answer = answer);
            let payment = block_on(make(&kv, &node, ID, request())).unwrap();
            assert_eq!(payment.state, OnchainSendState::Negotiating);
            assert_eq!(read(&kv, ID).recorded, Recorded::Negotiating);
            let again = block_on(make(&kv, &node, ID, request())).unwrap_err();
            assert!(matches!(again.reason(), OnchainSendReason::Underway { .. }));
            assert_eq!(node.asked().len(), 1, "{answer:?}");
        }
    }

    #[test]
    fn a_failed_send_is_tried_again_only_once_every_round_of_it_is_dead() {
        for (pending, state, goes) in [
            (false, None, true),
            (false, Some(Dead), true),
            (false, Some(Signed), false),
            (false, Some(Undecided), false),
            (true, None, false),
            (true, Some(Dead), false),
        ] {
            let (_, kv) = store();
            let node = FakeNode::usable();
            node.set(|fake| fake.answer = Answer::Refuses(NodeError::ChannelSplicingFailed));
            block_on(make(&kv, &node, ID, request())).unwrap_err();
            let (_, first) = node.asked()[0].clone();
            // A crash brought back what LDK had of it.
            node.set(|fake| {
                fake.answer = Answer::Takes;
                fake.ldk.pending = pending.then_some(first).into_iter().collect();
                let rounds = state.map(|state| (first, round(7, state)));
                fake.ldk.rounds = rounds.into_iter().collect();
            });
            let retried = block_on(make(&kv, &node, ID, request()));
            assert_eq!(node.asked().len(), if goes { 2 } else { 1 });
            match retried.map_err(OnchainSendError::into_reason) {
                Err(OnchainSendReason::Underway { existing }) => {
                    assert!(!goes);
                    assert!(!matches!(existing.state, OnchainSendState::Failed(_)));
                }
                retried => assert!(goes && retried.is_ok(), "{retried:?}"),
            }
        }
    }

    #[test]
    fn a_repeated_request_is_answered_with_its_send_whatever_the_channel_does() {
        let (_, kv) = store();
        let node = FakeNode::usable();
        let first = block_on(make(&kv, &node, ID, request())).unwrap();
        let (_, splice) = node.asked()[0].clone();
        let states: [(Vec<ChannelDetails>, _); 4] = [
            (node.ldk().channels, OnchainSendState::Negotiating),
            (vec![], OnchainSendState::Negotiating),
            (vec![offline()], OnchainSendState::Negotiating),
            (vec![usable_channel()], first.state),
        ];
        for (channels, state) in states {
            node.set(|fake| fake.ldk.channels = channels);
            let again = block_on(make(&kv, &node, ID, request())).unwrap_err();
            assert_eq!(again.kind(), ErrorKind::State);
            let again = again.into_reason();
            let OnchainSendReason::Underway { existing } = again else {
                panic!("{again:?}");
            };
            assert_eq!(existing.state, state);
            let other = block_on(make(&kv, &node, ID, other())).unwrap_err();
            assert_eq!(other.kind(), ErrorKind::State);
            assert!(matches!(
                other.reason(),
                OnchainSendReason::OtherRequest { existing } if existing.amount == first.amount
            ));
        }
        node.set(|fake| {
            fake.ldk.pending.clear();
            fake.ldk.rounds = vec![(splice, round(7, Signed))];
        });
        hear(&kv, &node.ldk(), &signed_event(Some(splice), 7)).unwrap();
        let again = block_on(make(&kv, &node, ID, request())).unwrap_err();
        assert!(matches!(
            again.reason(),
            OnchainSendReason::Underway { existing } if matches!(
                existing.state,
                OnchainSendState::Signed(signed) if signed.state == SignedState::Confirming
            )
        ));
        assert_eq!(node.asked().len(), 1);
    }

    #[test]
    fn of_two_requests_at_once_ldk_is_asked_for_one() {
        const OTHER_ID: OnchainSendId = OnchainSendId([0xcd; 32]);
        for (id, second) in [
            (ID, request()),
            (ID, other()),
            (OTHER_ID, request()),
            (OTHER_ID, other_amount()),
        ] {
            let is_same = second == request();
            let memory = Arc::new(Memory::default());
            let kv = interleaved(&memory, usize::MAX);
            let node = FakeNode::usable();
            let slot = SpliceSlot::default();
            let (first, second) = block_on(async {
                tokio::join!(
                    send_on(&kv, &node, &slot, ID, request()),
                    send_on(&kv, &node, &slot, id, second.clone()),
                )
            });
            assert!(first.is_ok(), "{first:?}");
            let refused = second.unwrap_err();
            let is_expected = match refused.reason() {
                OnchainSendReason::DuplicateInFlight { existing } => {
                    id == OTHER_ID && is_same && existing.id == ID
                }
                OnchainSendReason::OtherRequest { existing } => {
                    id == ID && !is_same && existing.rate.fee_rate() == ESTIMATE
                }
                OnchainSendReason::Refused(refused) => {
                    id == OTHER_ID
                        && !is_same
                        && *refused == Refused::SpliceUnlocked(UnlockedSplice::Negotiating)
                }
                OnchainSendReason::Underway { .. } => id == ID && is_same,
                _ => false,
            };
            assert!(is_expected, "{refused:?}");
            assert_eq!(node.asked().len(), 1);
        }
    }

    /// `future`'s output, or `None` once it still waits after `polls` polls, and is dropped.
    async fn within_polls<F: Future>(polls: usize, future: F) -> Option<F::Output> {
        let mut future = pin!(future);
        let mut left = polls;
        poll_fn(|context| {
            if left == 0 {
                return Poll::Ready(None);
            }
            left -= 1;
            match future.as_mut().poll(context) {
                Poll::Pending if left == 0 => Poll::Ready(None),
                polled => polled.map(Some),
            }
        })
        .await
    }

    #[test]
    fn a_client_gone_at_any_await_leaves_no_send_or_one_that_ldk_has() {
        let mut went = [0_usize; 2];
        for polls in 0.. {
            let memory = Arc::new(Memory::default());
            let kv = interleaved(&memory, usize::MAX);
            let node = FakeNode::usable();
            let slot = SpliceSlot::default();
            let is_done = block_on(async {
                let buying = slot.buy().await;
                let sending = send_on(&kv, &node, &slot, ID, request());
                let (made, ()) = tokio::join!(within_polls(polls, sending), async {
                    tokio::task::yield_now().await;
                    drop(buying);
                });
                // Free once the send, if it began, has ended.
                drop(slot.start().await);
                made.is_some()
            });
            let recorded = block_on(kv.onchain_send(ID)).unwrap();
            let asked = node.asked();
            assert_eq!(asked.len(), usize::from(recorded.is_some()));
            if let Some(send) = recorded {
                assert_eq!(send.current_user_splice_id_for_test(), Some(asked[0].1));
                assert!(send.attempt.built.is_some());
            }
            went[asked.len()] += 1;

            let again = block_on(make(&kv, &node, ID, request()));
            assert_eq!(again.is_ok(), asked.is_empty(), "{again:?}");
            assert_eq!(node.asked().len(), 1);
            if is_done {
                break;
            }
        }
        // At once and while it waited; then after the send began, besides the time it stayed.
        assert!(went[0] >= 2 && went[1] >= 2, "{went:?}");
    }

    /// Makes a send in a store that fails after `writes` writes, starts again if the process died
    /// then, and repeats the request.
    fn cut_short(
        answer: Answer,
        writes: usize,
        [is_retry, keeps_failed, keeps_splice, restarts]: [bool; 4],
    ) {
        let memory = Arc::new(Memory::default());
        if is_retry {
            let kv = interleaved(&memory, usize::MAX);
            block_on(begin_unasked(&kv, ID, request(), ESTIMATE));
        }
        let node = FakeNode::usable();
        node.set(|fake| fake.answer = answer);
        let failing = if keeps_failed {
            keeping_failed
        } else {
            interleaved
        };
        let made = block_on(make(&failing(&memory, writes), &node, ID, request()));
        let case = format!(
            "{answer:?}, retry {is_retry}, keeps failed {keeps_failed}, keeps splice \
             {keeps_splice}, restarts {restarts}, {writes} writes: {made:?}"
        );
        // A retry settles the lost attempt first.
        let recorded_by = if is_retry { 2 } else { 1 };
        assert_eq!(
            node.asked().len(),
            usize::from(writes >= recorded_by),
            "{case}"
        );
        if writes < recorded_by {
            let error = made.as_ref().unwrap_err();
            let is_told = match error.reason() {
                OnchainSendReason::Unread(_) => writes + 1 < recorded_by,
                OnchainSendReason::Unrecorded(_) => writes + 1 == recorded_by,
                _ => false,
            };
            assert!(is_told, "{case}");
        }

        node.set(|fake| {
            fake.answer = Answer::Takes;
            if restarts && !keeps_splice {
                fake.ldk.pending.clear();
                fake.ldk.channels = vec![usable_channel()];
            }
        });
        let has_splice = !node.ldk().pending.is_empty();
        let kv = interleaved(&memory, usize::MAX);
        if restarts {
            repair_by(&kv, &node.ldk()).unwrap();
            let known = block_on(kv.onchain_send(ID)).unwrap();
            if let Some((_, asked)) = node.asked().last() {
                assert_eq!(
                    known.as_ref().unwrap().current_user_splice_id_for_test(),
                    Some(*asked),
                    "{case}"
                );
            }
            let is_negotiating = known.is_some_and(|send| send.recorded == Recorded::Negotiating);
            assert_eq!(is_negotiating, has_splice, "{case}");
        }

        let asked = node.asked().len();
        let again = block_on(make(&kv, &node, ID, request()));
        assert_eq!(again.is_ok(), !has_splice, "{case}: {again:?}");
        assert_eq!(
            node.asked().len() - asked,
            usize::from(!has_splice),
            "{case}"
        );
        assert_eq!(node.ldk().pending.len(), 1, "{case}");
    }

    #[test]
    fn a_send_cut_short_at_any_write_kept_or_not_is_repaired_and_repeating_it_pays_once() {
        let failed = NodeError::ChannelSplicingFailed;
        for answer in [
            Answer::Takes,
            Answer::Refuses(failed),
            Answer::TakesAndPanics,
        ] {
            // One more than any send makes, so the last runs to its end.
            for writes in 0..=4 {
                for flags in 0..16_u8 {
                    let flag = |at: u8| flags >> at & 1 == 1;
                    cut_short(answer, writes, [flag(0), flag(1), flag(2), flag(3)]);
                }
            }
        }
    }

    #[test]
    fn what_ldk_built_not_being_recorded_is_an_error_that_says_ldk_has_the_send() {
        let memory = Arc::new(Memory::default());
        let node = FakeNode::usable();
        let error = block_on(make(&interleaved(&memory, 1), &node, ID, request())).unwrap_err();
        assert!(matches!(
            error.reason(),
            OnchainSendReason::BuiltUnrecorded(_)
        ));
        assert_eq!(error.kind(), ErrorKind::Internal);

        let memory = Arc::new(Memory::default());
        node.set(|fake| {
            fake.ldk = FakeNode::usable().ldk();
            fake.answer = Answer::Refuses(NodeError::ChannelSplicingFailed);
        });
        let error = block_on(make(&interleaved(&memory, 1), &node, ID, request())).unwrap_err();
        assert!(matches!(
            error.reason(),
            OnchainSendReason::Unsettled { why, .. }
                if matches!(**why, OnchainSendReason::SpliceRefused { .. })
        ));
        assert_eq!(error.kind(), ErrorKind::Internal);
    }

    #[test]
    fn until_ldks_answer_is_on_record_no_splice_in_starts_and_no_event_changes_the_send() {
        let (_, kv) = store();
        let node = FakeNode::usable();
        let slot = SpliceSlot::default();
        let (reached, is_reached) = mpsc::channel();
        let (open, opened) = mpsc::channel();
        node.set(|fake| fake.gate = Some((reached, opened)));
        block_on(async {
            let sending = send_on(&kv, &node, &slot, ID, request());
            let during = async {
                tokio::task::spawn_blocking(move || is_reached.recv().unwrap())
                    .await
                    .unwrap();
                let mut starts = Starts::new(slot.clone());
                assert!(starts.try_start().is_none());
                // LDK has nothing of the attempt yet, so settling it now would fail it.
                let node_oracle = oracle(&node);
                let mut read = pin!(kv.onchain_payment(ID, &node_oracle));
                assert!(within_polls(1, read.as_mut()).await.is_none());
                open.send(()).unwrap();
                let shown = read.await.unwrap().unwrap();
                assert_eq!(shown.state, OnchainSendState::Negotiating);
                assert!(
                    kv.onchain_send(ID)
                        .await
                        .unwrap()
                        .unwrap()
                        .attempt
                        .built
                        .is_some()
                );
                drop(starts.queued().await);
            };
            let (made, ()) = tokio::join!(sending, during);
            made.unwrap();
        });
    }

    #[test]
    fn a_send_waits_for_the_slot_without_its_lock_and_is_refused_after_its_bound() {
        let (_, kv) = store();
        let node = FakeNode::usable();
        let slot = SpliceSlot::default();
        block_on(async {
            // A start the event loop queued has the slot before the loop takes it up, and the loop
            // may first wait for the lock of a send.
            let mut starts = Starts::new(slot.clone());
            let buying = slot.buy().await;
            assert!(starts.try_start().is_none());
            assert!(within_polls(1, starts.queued()).await.is_none());
            drop(buying);
            let mut sending = pin!(send_on(&kv, &node, &slot, ID, request()));
            assert!(within_polls(1, sending.as_mut()).await.is_none());
            let node_oracle = oracle(&node);
            let read = kv.onchain_payment(ID, &node_oracle);
            assert_eq!(within_polls(1, read).await.unwrap().unwrap(), None);
            drop(starts.queued().await);
            sending.await.unwrap();

            let _buying = slot.buy().await;
            let wait = Duration::from_millis(1);
            let send = async |id| {
                sender(&kv, &node)
                    .send_on(
                        &Handle::current(),
                        &slot,
                        wait,
                        id,
                        request(),
                        DuplicateSend::Refuse,
                    )
                    .await
            };
            let id = OnchainSendId([0xcd; 32]);
            let refused = send(id).await.unwrap_err();
            assert!(matches!(
                refused.reason(),
                OnchainSendReason::SlotTaken { waited } if *waited == wait
            ));
            assert_eq!(refused.kind(), ErrorKind::Transient);
            assert_eq!(kv.onchain_send(id).await.unwrap(), None);
            // One already made is answered with itself all the same.
            let made = send(ID).await.unwrap_err();
            assert!(matches!(made.reason(), OnchainSendReason::Underway { .. }));
            assert_eq!(node.asked().len(), 1);
        });
    }

    #[test]
    fn a_repeat_is_told_the_state_is_unknown_while_the_first_request_is_stalled() {
        let (_, kv) = store();
        let node = FakeNode::usable();
        let slot = SpliceSlot::default();
        let (reached, is_reached) = mpsc::channel();
        let (open, opened) = mpsc::channel();
        node.set(|fake| fake.gate = Some((reached, opened)));
        let wait = Duration::from_millis(1);
        block_on(async {
            let repeats = async {
                tokio::task::spawn_blocking(move || is_reached.recv().unwrap())
                    .await
                    .unwrap();
                let repeat = async |request| {
                    sender(&kv, &node)
                        .send_on(
                            &Handle::current(),
                            &slot,
                            wait,
                            ID,
                            request,
                            DuplicateSend::Refuse,
                        )
                        .await
                };
                for request in [request(), other()] {
                    let answer = tokio::time::timeout(Duration::from_secs(10), repeat(request));
                    let unknown = answer.await.expect("no answer").unwrap_err();
                    assert!(matches!(
                        unknown.reason(),
                        OnchainSendReason::StateUnknown { waited } if *waited == wait
                    ));
                    assert_eq!(unknown.kind(), ErrorKind::Transient);
                }
                open.send(()).unwrap();
            };
            let (made, ()) = tokio::join!(send_on(&kv, &node, &slot, ID, request()), repeats);
            made.unwrap();
        });
        assert_eq!(node.asked().len(), 1);
    }

    #[test]
    fn a_fail_stopped_node_is_asked_for_no_send_and_its_cause_is_kept() {
        let stop = FailStop {
            operation: tender_ldk_engine::FailStopOperation::InputOwnersWrite,
            record: tender_ldk_engine::FailStopRecord::InputOwners,
            cause: tender_ldk_engine::FailStopCause::Cancelled,
        };
        let is_kept = |error: &OnchainSendError| {
            assert_eq!(error.kind(), ErrorKind::Transient);
            matches!(error.reason(), OnchainSendReason::FailStopped(kept) if **kept == stop)
        };
        let node = FakeNode::over(Ldk::default());
        node.set(|fake| fake.fail_stop = Some(stop.clone()));
        assert!(is_kept(&refused(&node, request())));

        // It stops while LDK Node is asked.
        for error in [NodeError::FailStopped, NodeError::NotRunning] {
            let (_, kv) = store();
            let node = FakeNode::usable();
            node.set(|fake| {
                fake.answer = Answer::Refuses(error);
                fake.stops_with = Some(stop.clone());
            });
            let stopped = block_on(make(&kv, &node, ID, request())).unwrap_err();
            assert!(is_kept(&stopped));
            assert_eq!(
                read(&kv, ID).recorded,
                Recorded::Failed(OnchainSendFailure::Refused)
            );
            let node = FakeNode::usable();
            node.set(|fake| {
                fake.max = Err(error);
                fake.stops_with = Some(stop.clone());
            });
            assert!(is_kept(&refused(&node, request())));
        }
    }

    #[test]
    fn a_task_that_ends_without_an_answer_is_the_wallets_fault_only_if_it_panicked() {
        let shut_down = || crate::cancelled();
        let panicked =
            || block_on(async { tokio::spawn(async { panic!("lost") }).await }).unwrap_err();
        for (source, kind) in [
            (shut_down as fn() -> JoinError, ErrorKind::Transient),
            (panicked, ErrorKind::Internal),
        ] {
            for reason in [
                OnchainSendReason::Decide(source()),
                OnchainSendReason::Lost(source()),
                OnchainSendReason::Unfinished(source()),
                OnchainSendReason::Unread(SettleError::Ask {
                    id: ID,
                    source: source(),
                }),
            ] {
                let error = OnchainSendError::new(ID, reason);
                assert_eq!(error.kind(), kind, "{error}");
            }
        }
    }

    #[test]
    fn an_error_names_the_send_and_its_reason() {
        let node = FakeNode::over(Ldk {
            channels: vec![offline()],
            ..Ldk::default()
        });
        let error = refused(&node, request());
        assert_eq!(
            error.to_string(),
            format!("send {ID}: the LSP is not connected, or its channel not yet reestablished")
        );
    }

    #[test]
    fn a_record_that_cannot_be_settled_is_unread() {
        let memory = Arc::new(Memory::default());
        block_on(begin_unasked(
            &interleaved(&memory, usize::MAX),
            ID,
            request(),
            ESTIMATE,
        ));
        // Settling the lost attempt fails.
        let kv = interleaved(&memory, 0);
        let node = FakeNode::usable();
        for request in [request(), other()] {
            let unread = block_on(make(&kv, &node, ID, request)).unwrap_err();
            assert!(matches!(unread.reason(), OnchainSendReason::Unread(_)));
        }
    }

    #[test]
    fn another_negotiating_send_holds_back_a_new_send_until_it_has_a_round_or_settles() {
        const OTHER_ID: OnchainSendId = OnchainSendId([0xcd; 32]);
        let (_, kv) = store();
        let node = FakeNode::usable();
        block_on(make(&kv, &node, OTHER_ID, request())).unwrap();
        let (_, other_splice) = node.asked()[0].clone();
        node.set(|fake| {
            fake.ldk.channels = vec![usable_channel()];
            fake.ldk.pending.clear();
        });
        let blocked = block_on(make(&kv, &node, ID, other_amount())).unwrap_err();
        assert_eq!(blocked.kind(), ErrorKind::State);
        assert!(matches!(
            blocked.reason(),
            OnchainSendReason::Refused(Refused::SpliceUnlocked(UnlockedSplice::Negotiating))
        ));
        assert_eq!(block_on(kv.onchain_send(ID)).unwrap(), None);
        assert_eq!(node.asked().len(), 1);

        node.set(|fake| fake.ldk.rounds = vec![(other_splice, round(7, Undecided))]);
        block_on(make(&kv, &node, ID, other_amount())).unwrap();
        assert_eq!(node.asked().len(), 2);

        let (_, kv) = store();
        let node = FakeNode::usable();
        block_on(begin_unasked(&kv, OTHER_ID, request(), ESTIMATE));
        block_on(make(&kv, &node, ID, request())).unwrap();
        assert_eq!(
            read(&kv, OTHER_ID).recorded,
            Recorded::Failed(OnchainSendFailure::Interrupted)
        );
        assert_eq!(node.asked().len(), 1);
    }

    fn confirmed_round(tx_byte: u8) -> tender_ldk_engine::SpliceOutRound {
        use tender_ldk_engine::bitcoin::BlockHash;
        use tender_ldk_engine::bitcoin::hashes::Hash as _;
        tender_ldk_engine::SpliceOutRound {
            txid: Txid::from_byte_array([tx_byte; 32]),
            status: tender_ldk_engine::SpliceTxStatus::Confirmed {
                height: 100,
                block_hash: BlockHash::all_zeros(),
                confirmations: 1,
            },
            state: Signed,
        }
    }

    fn conflicted_round(tx_byte: u8, by_byte: u8) -> tender_ldk_engine::SpliceOutRound {
        use tender_ldk_engine::bitcoin::hashes::Hash as _;
        tender_ldk_engine::SpliceOutRound {
            txid: Txid::from_byte_array([tx_byte; 32]),
            status: tender_ldk_engine::SpliceTxStatus::Conflicted {
                by: Txid::from_byte_array([by_byte; 32]),
                height: 100,
            },
            state: Dead,
        }
    }

    #[test]
    fn duplicate_address_and_amount_is_refused_while_negotiating_or_confirming() {
        const FIRST_ID: OnchainSendId = OnchainSendId([0x11; 32]);
        const SECOND_ID: OnchainSendId = OnchainSendId([0x22; 32]);

        let (_, kv) = store();
        let node = FakeNode::usable();
        let (first_attempt, _) = block_on(make_with(
            &kv,
            &node,
            FIRST_ID,
            request(),
            DuplicateSend::Refuse,
        ))
        .unwrap();
        assert_eq!(first_attempt, SendAttempt::First);
        let (_, first_splice) = node.asked()[0].clone();

        let different_rate = Request {
            fee: FeeSelection::Custom(named(4)),
            ..request()
        };
        let refused = block_on(make_with(
            &kv,
            &node,
            SECOND_ID,
            different_rate.clone(),
            DuplicateSend::Refuse,
        ))
        .unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::State);
        assert!(matches!(
            refused.reason(),
            OnchainSendReason::DuplicateInFlight { existing } if existing.id == FIRST_ID
        ));

        let same_id = block_on(make_with(
            &kv,
            &node,
            FIRST_ID,
            different_rate.clone(),
            DuplicateSend::Refuse,
        ))
        .unwrap_err();
        assert!(matches!(
            same_id.reason(),
            OnchainSendReason::OtherRequest { existing } if existing.id == FIRST_ID
        ));

        node.set(|fake| {
            fake.ldk.channels = vec![usable_channel()];
            fake.ldk.pending.clear();
            fake.ldk.rounds = vec![(first_splice, round(7, Signed))];
        });
        hear(&kv, &node.ldk(), &signed_event(Some(first_splice), 7)).unwrap();
        let confirming = block_on(make_with(
            &kv,
            &node,
            SECOND_ID,
            different_rate,
            DuplicateSend::Refuse,
        ))
        .unwrap_err();
        assert!(matches!(
            confirming.reason(),
            OnchainSendReason::DuplicateInFlight { existing }
                if existing.id == FIRST_ID
                    && matches!(
                        existing.state,
                        OnchainSendState::Signed(signed) if signed.state == SignedState::Confirming
                    )
        ));
    }

    #[test]
    fn duplicate_override_and_confirmed_earlier_send_allow_new_id() {
        const FIRST_ID: OnchainSendId = OnchainSendId([0x11; 32]);
        const SECOND_ID: OnchainSendId = OnchainSendId([0x22; 32]);
        const THIRD_ID: OnchainSendId = OnchainSendId([0x33; 32]);

        let (_, kv) = store();
        let node = FakeNode::usable();
        block_on(make_with(
            &kv,
            &node,
            FIRST_ID,
            request(),
            DuplicateSend::Refuse,
        ))
        .unwrap();
        let (_, first_splice) = node.asked()[0].clone();

        node.set(|fake| {
            fake.ldk.channels = vec![usable_channel()];
            fake.ldk.pending.clear();
            fake.ldk.best_height = 100;
            fake.ldk.rounds = vec![(first_splice, conflicted_round(7, 9))];
        });
        hear(&kv, &node.ldk(), &signed_event(Some(first_splice), 7)).unwrap();
        let shallow_conflicted = block_on(make_with(
            &kv,
            &node,
            SECOND_ID,
            request(),
            DuplicateSend::Refuse,
        ))
        .unwrap_err();
        assert!(matches!(
            shallow_conflicted.reason(),
            OnchainSendReason::DuplicateInFlight { existing } if existing.id == FIRST_ID
        ));

        let (allowed_attempt, _) = block_on(make_with(
            &kv,
            &node,
            SECOND_ID,
            request(),
            DuplicateSend::Allow,
        ))
        .unwrap();
        assert_eq!(allowed_attempt, SendAttempt::First);

        let (_, second_splice) = node.asked()[1].clone();
        node.set(|fake| {
            fake.ldk.channels = vec![usable_channel()];
            fake.ldk.pending.clear();
            fake.ldk.rounds = vec![
                (first_splice, confirmed_round(7)),
                (second_splice, confirmed_round(8)),
            ];
        });
        hear(&kv, &node.ldk(), &signed_event(Some(second_splice), 8)).unwrap();
        let (third_attempt, _) = block_on(make_with(
            &kv,
            &node,
            THIRD_ID,
            request(),
            DuplicateSend::Refuse,
        ))
        .unwrap();
        assert_eq!(third_attempt, SendAttempt::First);
    }

    #[test]
    fn request_id_is_checked_before_duplicate_scan() {
        const EXISTING_ID: OnchainSendId = OnchainSendId([0x11; 32]);
        const IN_FLIGHT_ID: OnchainSendId = OnchainSendId([0x22; 32]);
        const SECOND_IN_FLIGHT: OnchainSendId = OnchainSendId([0x33; 32]);

        let (_, kv) = store();
        let node = FakeNode::usable();
        block_on(make_with(
            &kv,
            &node,
            EXISTING_ID,
            other_amount(),
            DuplicateSend::Refuse,
        ))
        .unwrap();
        let (_, existing_splice) = node.asked()[0].clone();
        node.set(|fake| {
            fake.ldk.channels = vec![usable_channel()];
            fake.ldk.pending.clear();
            fake.ldk.rounds = vec![(existing_splice, confirmed_round(6))];
        });
        hear(&kv, &node.ldk(), &signed_event(Some(existing_splice), 6)).unwrap();

        block_on(make_with(
            &kv,
            &node,
            IN_FLIGHT_ID,
            request(),
            DuplicateSend::Refuse,
        ))
        .unwrap();

        let other_req = block_on(make_with(
            &kv,
            &node,
            EXISTING_ID,
            request(),
            DuplicateSend::Refuse,
        ))
        .unwrap_err();
        assert_eq!(other_req.kind(), ErrorKind::State);
        assert!(matches!(
            other_req.reason(),
            OnchainSendReason::OtherRequest { existing } if existing.id == EXISTING_ID
        ));

        let (_, in_flight_splice) = node.asked()[1].clone();
        node.set(|fake| {
            fake.ldk.channels = vec![usable_channel()];
            fake.ldk.pending.clear();
            fake.ldk.best_height = 100;
            fake.ldk.rounds = vec![
                (existing_splice, confirmed_round(6)),
                (in_flight_splice, conflicted_round(7, 9)),
            ];
        });
        hear(&kv, &node.ldk(), &signed_event(Some(in_flight_splice), 7)).unwrap();

        block_on(make_with(
            &kv,
            &node,
            SECOND_IN_FLIGHT,
            request(),
            DuplicateSend::Allow,
        ))
        .unwrap();

        let underway = block_on(make_with(
            &kv,
            &node,
            IN_FLIGHT_ID,
            request(),
            DuplicateSend::Refuse,
        ))
        .unwrap_err();
        assert_eq!(underway.kind(), ErrorKind::State);
        assert!(matches!(
            underway.reason(),
            OnchainSendReason::Underway { existing } if existing.id == IN_FLIGHT_ID
        ));
    }

    #[test]
    fn retrying_a_failed_send_is_refused_while_another_id_may_still_confirm() {
        const FAILED_ID: OnchainSendId = OnchainSendId([0x11; 32]);
        const IN_FLIGHT_ID: OnchainSendId = OnchainSendId([0x22; 32]);

        let (_, kv) = store();
        let node = FakeNode::usable();
        node.set(|fake| fake.answer = Answer::Refuses(NodeError::InsufficientFunds));
        assert!(
            block_on(make_with(
                &kv,
                &node,
                FAILED_ID,
                request(),
                DuplicateSend::Refuse
            ))
            .is_err()
        );

        node.set(|fake| fake.answer = Answer::Takes);
        block_on(make_with(
            &kv,
            &node,
            IN_FLIGHT_ID,
            request(),
            DuplicateSend::Refuse,
        ))
        .unwrap();
        let (_, in_flight_splice) = node.asked()[1].clone();

        let duplicate = block_on(make_with(
            &kv,
            &node,
            FAILED_ID,
            request(),
            DuplicateSend::Refuse,
        ))
        .unwrap_err();
        assert_eq!(duplicate.kind(), ErrorKind::State);
        assert!(matches!(
            duplicate.reason(),
            OnchainSendReason::DuplicateInFlight { existing } if existing.id == IN_FLIGHT_ID
        ));

        node.set(|fake| {
            fake.ldk.channels = vec![usable_channel()];
            fake.ldk.pending.clear();
            fake.ldk.best_height = 100;
            fake.ldk.rounds = vec![(in_flight_splice, conflicted_round(7, 9))];
        });
        hear(&kv, &node.ldk(), &signed_event(Some(in_flight_splice), 7)).unwrap();
        let (attempt, payment) = block_on(make_with(
            &kv,
            &node,
            FAILED_ID,
            request(),
            DuplicateSend::Allow,
        ))
        .unwrap();
        assert_eq!(attempt, SendAttempt::Again);
        assert_eq!(payment.id, FAILED_ID);
    }

    #[test]
    fn retrying_a_failed_send_returns_attempt_again() {
        let (_, kv) = store();
        let node = FakeNode::usable();
        node.set(|fake| fake.answer = Answer::Refuses(NodeError::InsufficientFunds));
        let refused = block_on(make_with(&kv, &node, ID, request(), DuplicateSend::Refuse));
        assert!(refused.is_err());

        node.set(|fake| fake.answer = Answer::Takes);
        let (attempt, payment) =
            block_on(make_with(&kv, &node, ID, request(), DuplicateSend::Refuse)).unwrap();
        assert_eq!(attempt, SendAttempt::Again);
        assert_eq!(payment.id, ID);
        assert_eq!(payment.state, OnchainSendState::Negotiating);
    }

    #[test]
    fn a_negotiating_splice_in_record_holds_back_a_send_but_not_a_repeat() {
        let (_, kv) = store();
        let node = FakeNode::usable();
        let splice_in = crate::kv::SpliceInRecord {
            user_splice_id: UserSpliceId(55),
            rate: ESTIMATE,
            contribution: None,
            state: SpliceInRecordState::Negotiating,
        };
        block_on(kv.write_splice_in(&splice_in)).unwrap();

        let blocked = block_on(make(&kv, &node, ID, request())).unwrap_err();
        assert!(matches!(
            blocked.reason(),
            OnchainSendReason::Refused(Refused::SpliceUnlocked(UnlockedSplice::Negotiating))
        ));
        assert_eq!(block_on(kv.onchain_send(ID)).unwrap(), None);

        let with_signed = crate::kv::SpliceInRecord {
            state: signed(
                <Txid as tender_ldk_engine::bitcoin::hashes::Hash>::from_byte_array([0x11; 32]),
            ),
            ..splice_in
        };
        block_on(kv.write_splice_in(&with_signed)).unwrap();
        block_on(make(&kv, &node, ID, request())).unwrap();

        block_on(kv.write_splice_in(&splice_in)).unwrap();
        let repeat = block_on(make(&kv, &node, ID, request())).unwrap_err();
        assert!(matches!(
            repeat.reason(),
            OnchainSendReason::Underway { .. }
        ));
        let other_req = block_on(make(&kv, &node, ID, other())).unwrap_err();
        assert!(matches!(
            other_req.reason(),
            OnchainSendReason::OtherRequest { .. }
        ));
    }

    fn op_id(id: OnchainSendId, version: u32) -> OnchainOperationId {
        OnchainOperationId {
            payment_id: PaymentId(id.0),
            version,
        }
    }

    fn coin(value: u64, confirmed: bool, locked: bool) -> Unspent {
        Unspent {
            value: Sat(value),
            confirmed,
            locked,
        }
    }

    #[test]
    fn a_direct_send_prepares_records_emits_and_tracks_onchain_state() {
        let (_, kv) = store();
        let mut events = kv.onchain_sends.attach_events();
        let node = FakeNode::direct(
            vec![
                coin(80_000, true, false),
                coin(10_000, false, false),
                coin(5_000, true, true),
            ],
            79_300,
        );
        let prepared = direct_prepared(9, 50_000, 700, ESTIMATE);
        node.set(|fake| fake.direct_answer = DirectAnswer::Prepares(prepared));

        let (attempt, payment) =
            block_on(make_with(&kv, &node, ID, request(), DuplicateSend::Refuse)).unwrap();
        assert_eq!(attempt, SendAttempt::First);
        assert_eq!(payment.built_amount, Some(Sat(50_000)));
        assert!(matches!(
            payment.state,
            OnchainSendState::Signed(signed)
                if signed.state == SignedState::Confirming && signed.version.txid == prepared.txid
        ));
        assert_eq!(
            events.try_recv(),
            Ok(OnchainSendEvent::Confirming {
                id: ID,
                txid: prepared.txid,
            })
        );
        assert_eq!(node.fake().direct_broadcasts, vec![op_id(ID, 0)]);
        let stored = read(&kv, ID);
        assert_eq!(stored.attempt.kind, AttemptKind::Direct { version: 0 });
        assert_eq!(stored.next_direct_version, 1);
        assert!(matches!(stored.recorded, Recorded::Signed(_)));

        let sync = Event::OnchainWalletSynced {
            tip_height: 100,
            txids: Vec::new(),
            txs: Vec::new(),
        };
        assert_eq!(hear(&kv, &node.ldk(), &sync).unwrap(), vec![]);
        node.set(|fake| {
            fake.ldk.tx_statuses.insert(
                prepared.txid,
                OnchainTxStatus::Confirmed {
                    height: 100,
                    block_hash: BlockHash::all_zeros(),
                    confirmations: 1,
                },
            );
        });
        assert_eq!(
            hear(&kv, &node.ldk(), &sync).unwrap(),
            vec![OnchainSendEvent::Confirmed {
                id: ID,
                txid: prepared.txid,
            }]
        );
        node.set(|fake| {
            fake.ldk
                .tx_statuses
                .insert(prepared.txid, OnchainTxStatus::Unconfirmed);
        });
        assert_eq!(
            hear(&kv, &node.ldk(), &sync).unwrap(),
            vec![OnchainSendEvent::Confirming {
                id: ID,
                txid: prepared.txid,
            }]
        );
        node.set(|fake| {
            fake.ldk.tx_statuses.insert(
                prepared.txid,
                OnchainTxStatus::Conflicted {
                    by: Txid::from_byte_array([0xee; 32]),
                    height: 101,
                },
            );
        });
        assert_eq!(
            hear(&kv, &node.ldk(), &sync).unwrap(),
            vec![OnchainSendEvent::Conflicted {
                id: ID,
                txid: prepared.txid,
            }]
        );
    }

    #[test]
    fn a_direct_all_send_spends_confirmed_unlocked_coins_only() {
        let (_, kv) = store();
        let node = FakeNode::direct(
            vec![
                coin(80_000, true, false),
                coin(10_000, false, false),
                coin(5_000, true, true),
            ],
            79_300,
        );
        let all_id = OnchainSendId([0xcd; 32]);
        let all_req = Request {
            amount: Amount::All,
            ..request()
        };
        let all_prepared = direct_prepared(11, 79_300, 700, ESTIMATE);
        node.set(|fake| fake.direct_answer = DirectAnswer::Prepares(all_prepared));
        let (_, all_payment) = block_on(make_with(
            &kv,
            &node,
            all_id,
            all_req.clone(),
            DuplicateSend::Refuse,
        ))
        .unwrap();
        assert_eq!(all_payment.built_amount, Some(Sat(79_300)));
        assert_eq!(
            node.fake().direct_asked.last().unwrap().1.amount,
            Amount::All
        );

        let no_spendable =
            FakeNode::direct(vec![coin(10_000, false, false), coin(5_000, true, true)], 0);
        let err = refused(&no_spendable, all_req);
        assert!(matches!(
            err.reason(),
            OnchainSendReason::Refused(Refused::NoSpendableCoin {
                left_out: LeftOut {
                    locked: Sat(5_000),
                    unconfirmed: Sat(10_000),
                },
            })
        ));
    }

    #[test]
    fn direct_send_is_refused_while_close_unresolved_and_allowed_once_swept() {
        let (_, kv) = store();
        let node = FakeNode::direct(vec![coin(80_000, true, false)], 79_300);
        node.set(|fake| fake.has_unresolved_close = true);

        let err = block_on(make(&kv, &node, ID, request())).unwrap_err();
        assert!(matches!(
            err.reason(),
            OnchainSendReason::Refused(Refused::CloseUnresolved)
        ));
        assert_eq!(err.kind(), ErrorKind::Transient);
        assert_eq!(block_on(kv.onchain_send(ID)).unwrap(), None);

        node.set(|fake| fake.has_unresolved_close = false);
        let payment = block_on(make(&kv, &node, ID, request())).unwrap();
        assert!(matches!(payment.state, OnchainSendState::Signed(_)));
    }

    #[test]
    fn direct_send_the_node_refuses_for_an_unresolved_close_fails_and_can_be_repeated() {
        let (_, kv) = store();
        let node = FakeNode::direct(vec![coin(80_000, true, false)], 79_300);
        node.set(|fake| {
            fake.direct_answer = DirectAnswer::Refuses(NodeError::ChannelCloseUnresolved);
        });

        let err = block_on(make(&kv, &node, ID, request())).unwrap_err();
        assert!(matches!(
            err.reason(),
            OnchainSendReason::Refused(Refused::CloseUnresolved)
        ));
        assert_eq!(err.kind(), ErrorKind::Transient);
        assert_eq!(
            read(&kv, ID).recorded,
            Recorded::Failed(OnchainSendFailure::Refused)
        );
        assert_eq!(
            node.fake().direct_broadcasts,
            Vec::<OnchainOperationId>::new()
        );

        node.set(|fake| {
            fake.direct_answer = DirectAnswer::Prepares(direct_prepared(13, 50_000, 700, ESTIMATE));
        });
        let payment = block_on(make(&kv, &node, ID, request())).unwrap();
        assert!(matches!(payment.state, OnchainSendState::Signed(_)));
    }

    #[test]
    fn bump_onchain_direct_the_node_refuses_for_an_unresolved_close_clears_pending() {
        let (_, kv) = store();
        let node = FakeNode::over(Ldk::default());
        let seeded = seed_direct_confirming(&kv, 0, 1, 7);
        node.set(|fake| {
            fake.direct_bump_answer = DirectBumpAnswer::Refuses(NodeError::ChannelCloseUnresolved);
        });

        let err = bump(&kv, &node, ID, 10).unwrap_err();
        assert!(matches!(err.reason(), BumpOnchainReason::CloseUnresolved));
        assert_eq!(err.kind(), ErrorKind::Transient);
        let stored = read(&kv, ID);
        assert_eq!(stored.pending_direct_bump(), None);
        assert_eq!(stored.recorded, seeded.recorded);
        assert_eq!(
            node.fake().direct_bump_recipients,
            vec![(seeded.request.address, Sat(50_000))]
        );
    }

    #[test]
    fn signed_unrecorded_direct_send_shows_confirming_and_reconciles_with_broadcast() {
        let memory = Arc::new(Memory::default());
        let kv = interleaved(&memory, 1);
        let node = FakeNode::direct(vec![coin(80_000, true, false)], 79_300);
        let prepared = direct_prepared(12, 50_000, 700, ESTIMATE);
        node.set(|fake| fake.direct_answer = DirectAnswer::Prepares(prepared));

        let err = block_on(make(&kv, &node, ID, request())).unwrap_err();
        assert!(matches!(
            err.reason(),
            OnchainSendReason::SignedUnrecorded(KvError::Io { .. })
        ));
        assert_eq!(err.kind(), ErrorKind::Internal);
        assert_eq!(read(&kv, ID).recorded, Recorded::Negotiating);
        assert_eq!(
            node.fake().direct_broadcasts,
            Vec::<OnchainOperationId>::new()
        );

        let node_oracle = oracle(&node);
        let shown = block_on(kv.onchain_payment(ID, &node_oracle))
            .unwrap()
            .unwrap();
        assert_eq!(shown.built_amount, Some(Sat(50_000)));
        assert!(matches!(
            shown.state,
            OnchainSendState::Signed(signed)
                if signed.state == SignedState::Confirming && signed.version.txid == prepared.txid
        ));

        let healthy_kv = interleaved(&memory, usize::MAX);
        let mut events = healthy_kv.onchain_sends.attach_events();
        let repeat = block_on(make(&healthy_kv, &node, ID, request())).unwrap_err();
        assert!(matches!(
            repeat.reason(),
            OnchainSendReason::Underway { .. }
        ));
        assert!(matches!(
            read(&healthy_kv, ID).recorded,
            Recorded::Signed(_)
        ));
        assert_eq!(node.fake().direct_broadcasts, vec![op_id(ID, 0)]);
        assert_eq!(
            events.try_recv(),
            Ok(OnchainSendEvent::Confirming {
                id: ID,
                txid: prepared.txid,
            })
        );
    }

    #[test]
    fn signed_unrecorded_direct_send_already_deep_emits_confirmed_and_closes_open_set() {
        let memory = Arc::new(Memory::default());
        let kv = interleaved(&memory, 1);
        let node = FakeNode::direct(vec![coin(80_000, true, false)], 79_300);
        let prepared = direct_prepared(21, 50_000, 700, ESTIMATE);
        node.set(|fake| fake.direct_answer = DirectAnswer::Prepares(prepared));

        let err = block_on(make(&kv, &node, ID, request())).unwrap_err();
        assert!(matches!(
            err.reason(),
            OnchainSendReason::SignedUnrecorded(KvError::Io { .. })
        ));

        node.set(|fake| {
            fake.ldk.best_height = 110;
            fake.ldk.tx_statuses.insert(
                prepared.txid,
                OnchainTxStatus::Confirmed {
                    height: 100,
                    block_hash: BlockHash::all_zeros(),
                    confirmations: 11,
                },
            );
        });
        let healthy_kv = interleaved(&memory, usize::MAX);
        let mut events = healthy_kv.onchain_sends.attach_events();
        let repeat = block_on(make(&healthy_kv, &node, ID, request())).unwrap_err();
        assert!(matches!(
            repeat.reason(),
            OnchainSendReason::Underway { .. }
        ));
        assert_eq!(
            events.try_recv(),
            Ok(OnchainSendEvent::Confirmed {
                id: ID,
                txid: prepared.txid,
            })
        );
        assert_eq!(
            events.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        );
        let sync = Event::OnchainWalletSynced {
            tip_height: 111,
            txids: Vec::new(),
            txs: Vec::new(),
        };
        assert_eq!(hear(&healthy_kv, &node.ldk(), &sync).unwrap(), vec![]);
    }

    #[test]
    fn fail_stopped_during_direct_prepare_leaves_negotiating_until_restart_repair() {
        let (_, kv) = store();
        let node = FakeNode::direct(vec![coin(80_000, true, false)], 79_300);
        let stop = FailStop {
            operation: tender_ldk_engine::FailStopOperation::PreparedOnchainTxWrite,
            record: tender_ldk_engine::FailStopRecord::Payment(PaymentId(ID.0)),
            cause: tender_ldk_engine::FailStopCause::Cancelled,
        };
        node.set(|fake| {
            fake.direct_answer = DirectAnswer::Refuses(NodeError::FailStopped);
            fake.stops_with = Some(stop);
        });

        let err = block_on(make(&kv, &node, ID, request())).unwrap_err();
        assert!(matches!(err.reason(), OnchainSendReason::FailStopped(_)));
        assert_eq!(err.kind(), ErrorKind::Transient);
        assert_eq!(read(&kv, ID).recorded, Recorded::Negotiating);

        let repeat = block_on(make(&kv, &node, ID, request())).unwrap_err();
        assert!(matches!(
            repeat.reason(),
            OnchainSendReason::Underway { .. }
        ));
        assert_eq!(read(&kv, ID).recorded, Recorded::Negotiating);

        let mut restarted_ldk = node.ldk();
        restarted_ldk.fail_stopped = false;
        repair_by(&kv, &restarted_ldk).unwrap();
        assert_eq!(
            read(&kv, ID).recorded,
            Recorded::Failed(OnchainSendFailure::Interrupted)
        );
    }

    #[test]
    fn direct_prepare_panic_recovers_if_prepared_or_keeps_negotiating_if_fail_stopped() {
        let prepared = direct_prepared(15, 50_000, 700, ESTIMATE);
        let (_, kv) = store();
        let mut events = kv.onchain_sends.attach_events();
        let node = FakeNode::direct(vec![coin(80_000, true, false)], 79_300);
        node.set(|fake| {
            fake.direct_answer = DirectAnswer::PreparesAndPanics(prepared);
        });
        let (_, recovered) =
            block_on(make_with(&kv, &node, ID, request(), DuplicateSend::Refuse)).unwrap();
        assert!(matches!(
            recovered.state,
            OnchainSendState::Signed(signed) if signed.version.txid == prepared.txid
        ));
        assert_eq!(node.fake().direct_broadcasts, vec![op_id(ID, 0)]);
        assert_eq!(
            events.try_recv(),
            Ok(OnchainSendEvent::Confirming {
                id: ID,
                txid: prepared.txid,
            })
        );

        let (_, kv_stop) = store();
        let node_stop = FakeNode::direct(vec![coin(80_000, true, false)], 79_300);
        node_stop.set(|fake| {
            fake.direct_answer = DirectAnswer::Panics;
            fake.stops_with = Some(FailStop {
                operation: tender_ldk_engine::FailStopOperation::PreparedOnchainTxWrite,
                record: tender_ldk_engine::FailStopRecord::Payment(PaymentId(ID.0)),
                cause: tender_ldk_engine::FailStopCause::Cancelled,
            });
        });
        let stopped = block_on(make(&kv_stop, &node_stop, ID, request())).unwrap_err();
        assert!(matches!(
            stopped.reason(),
            OnchainSendReason::FailStopped(_)
        ));
        assert_eq!(stopped.kind(), ErrorKind::Transient);
        assert_eq!(read(&kv_stop, ID).recorded, Recorded::Negotiating);

        let (_, kv_plain) = store();
        let node_plain = FakeNode::direct(vec![coin(80_000, true, false)], 79_300);
        node_plain.set(|fake| fake.direct_answer = DirectAnswer::Panics);
        let lost = block_on(make(&kv_plain, &node_plain, ID, request())).unwrap_err();
        assert!(matches!(lost.reason(), OnchainSendReason::Lost(_)));
        assert_eq!(lost.kind(), ErrorKind::Internal);
        assert_eq!(
            read(&kv_plain, ID).recorded,
            Recorded::Failed(OnchainSendFailure::Interrupted)
        );
    }

    #[test]
    fn corrupt_prepared_record_after_direct_refusal_returns_unsettled_and_keeps_negotiating() {
        let (_, kv) = store();
        let node = FakeNode::direct(vec![coin(80_000, true, false)], 79_300);
        node.set(|fake| {
            fake.direct_answer = DirectAnswer::Refuses(NodeError::InsufficientFunds);
            fake.ldk
                .prepared
                .insert(op_id(ID, 0), Ok(PreparedState::Corrupt));
        });

        let err = block_on(make(&kv, &node, ID, request())).unwrap_err();
        assert!(matches!(
            err.reason(),
            OnchainSendReason::Unsettled {
                source: SettleError::CorruptPrepared { id, version: 0 },
                ..
            } if *id == ID
        ));
        assert_eq!(err.kind(), ErrorKind::Internal);
        assert_eq!(read(&kv, ID).recorded, Recorded::Negotiating);
    }

    #[test]
    fn direct_send_blocks_duplicate_other_id_until_confirmed() {
        const SECOND_ID: OnchainSendId = OnchainSendId([0x22; 32]);

        let (_, kv) = store();
        let node = FakeNode::direct(vec![coin(80_000, true, false)], 79_300);
        let prepared = direct_prepared(23, 50_000, 700, ESTIMATE);
        node.set(|fake| fake.direct_answer = DirectAnswer::Prepares(prepared));
        block_on(make_with(&kv, &node, ID, request(), DuplicateSend::Refuse)).unwrap();

        let dup = block_on(make_with(
            &kv,
            &node,
            SECOND_ID,
            request(),
            DuplicateSend::Refuse,
        ))
        .unwrap_err();
        assert_eq!(dup.kind(), ErrorKind::State);
        assert!(matches!(
            dup.reason(),
            OnchainSendReason::DuplicateInFlight { existing } if existing.id == ID
        ));

        node.set(|fake| {
            fake.ldk.tx_statuses.insert(
                prepared.txid,
                OnchainTxStatus::Confirmed {
                    height: 100,
                    block_hash: BlockHash::all_zeros(),
                    confirmations: 1,
                },
            );
            fake.direct_answer = DirectAnswer::Prepares(direct_prepared(24, 50_000, 700, ESTIMATE));
        });
        let (attempt, _) = block_on(make_with(
            &kv,
            &node,
            SECOND_ID,
            request(),
            DuplicateSend::Refuse,
        ))
        .unwrap();
        assert_eq!(attempt, SendAttempt::First);
    }

    #[test]
    fn direct_refused_settles_failed_and_retries_increment_version_returning_again() {
        let (_, kv) = store();
        let node = FakeNode::direct(vec![coin(80_000, true, false)], 79_300);
        node.set(|fake| fake.direct_answer = DirectAnswer::Refuses(NodeError::InsufficientFunds));

        let err = block_on(make(&kv, &node, ID, request())).unwrap_err();
        assert!(matches!(
            err.reason(),
            OnchainSendReason::DirectRefused {
                source: NodeError::InsufficientFunds,
                ..
            }
        ));
        assert_eq!(err.kind(), ErrorKind::Transient);
        assert_eq!(
            read(&kv, ID).recorded,
            Recorded::Failed(OnchainSendFailure::Refused)
        );
        assert_eq!(read(&kv, ID).next_direct_version, 1);

        let prepared = direct_prepared(14, 50_000, 700, ESTIMATE);
        node.set(|fake| fake.direct_answer = DirectAnswer::Prepares(prepared));
        let (attempt, payment) =
            block_on(make_with(&kv, &node, ID, request(), DuplicateSend::Refuse)).unwrap();
        assert_eq!(attempt, SendAttempt::Again);
        assert!(matches!(payment.state, OnchainSendState::Signed(_)));
        let stored = read(&kv, ID);
        assert_eq!(stored.attempt.kind, AttemptKind::Direct { version: 1 });
        assert_eq!(stored.next_direct_version, 2);
        assert_eq!(node.fake().direct_broadcasts, vec![op_id(ID, 1)]);
    }

    #[test]
    fn cross_mode_retries_preserve_versions_and_replaced_splices() {
        let prepared = direct_prepared(14, 50_000, 700, ESTIMATE);

        let (_, kv_d2s) = store();
        let node_d2s = FakeNode::direct(vec![coin(80_000, true, false)], 79_300);
        node_d2s
            .set(|fake| fake.direct_answer = DirectAnswer::Refuses(NodeError::InsufficientFunds));
        block_on(make(&kv_d2s, &node_d2s, ID, request())).unwrap_err();
        node_d2s.set(|fake| fake.ldk.channels = vec![usable_channel()]);
        let (attempt, _) = block_on(make_with(
            &kv_d2s,
            &node_d2s,
            ID,
            request(),
            DuplicateSend::Refuse,
        ))
        .unwrap();
        assert_eq!(attempt, SendAttempt::Again);
        let stored_d2s = read(&kv_d2s, ID);
        assert!(matches!(stored_d2s.attempt.kind, AttemptKind::SpliceOut(_)));
        assert_eq!(stored_d2s.next_direct_version, 1);
        assert_eq!(stored_d2s.replaced, Vec::new());

        let (_, kv_s2d) = store();
        let node_s2d = FakeNode::usable();
        node_s2d.set(|fake| {
            fake.answer = Answer::Refuses(NodeError::ChannelSplicingFailed);
            fake.unspent = vec![coin(80_000, true, false)];
            fake.max_direct = Ok(79_300);
        });
        block_on(make(&kv_s2d, &node_s2d, ID, request())).unwrap_err();
        let AttemptKind::SpliceOut(first_splice) = read(&kv_s2d, ID).attempt.kind else {
            panic!("expected SpliceOut first attempt");
        };
        node_s2d.set(|fake| {
            fake.ldk.channels.clear();
            fake.direct_answer = DirectAnswer::Prepares(prepared);
        });
        let (attempt, _) = block_on(make_with(
            &kv_s2d,
            &node_s2d,
            ID,
            request(),
            DuplicateSend::Refuse,
        ))
        .unwrap();
        assert_eq!(attempt, SendAttempt::Again);
        let stored_s2d = read(&kv_s2d, ID);
        assert_eq!(stored_s2d.attempt.kind, AttemptKind::Direct { version: 0 });
        assert_eq!(stored_s2d.next_direct_version, 1);
        assert_eq!(stored_s2d.replaced, vec![first_splice]);
    }

    #[test]
    fn direct_send_caps_rates_past_u32_sat_per_kwu_without_asking_ldk() {
        let node = FakeNode::direct(vec![coin(80_000, true, false)], 79_300);
        let absurd = Request {
            fee: FeeSelection::Custom(named(u64::from(u32::MAX))),
            ..request()
        };
        let err = refused(&node, absurd);
        assert!(matches!(
            err.reason(),
            OnchainSendReason::Refused(Refused::OverMaximum { max: Sat(0), .. })
        ));
        assert_eq!(node.fake().max_asked, Vec::new());
    }

    #[test]
    fn cannot_send_direct_and_direct_version_exhausted_record_nothing() {
        let node = FakeNode::direct(vec![coin(80_000, true, false)], 0);
        node.set(|fake| fake.max_direct = Err(NodeError::NotRunning));
        let err = refused(&node, request());
        assert!(matches!(
            err.reason(),
            OnchainSendReason::CannotSendDirect {
                source: NodeError::NotRunning,
                ..
            }
        ));
        assert_eq!(err.kind(), ErrorKind::Transient);

        let (memory, kv) = store();
        let exhausted = OnchainSend {
            request: request(),
            attempt: Attempt {
                estimate: ESTIMATE,
                kind: AttemptKind::Direct {
                    version: u32::MAX - 1,
                },
                built: None,
            },
            next_direct_version: u32::MAX,
            replaced: Vec::new(),
            recorded: Recorded::Failed(OnchainSendFailure::Refused),
        };
        let bytes = crate::onchain_sends::encode_for_test(&exhausted);
        memory
            .write(
                crate::kv::PRIMARY,
                crate::kv::ONCHAIN_PAYMENTS_SECONDARY,
                &ID.to_string(),
                bytes,
            )
            .unwrap();
        let node = FakeNode::direct(vec![coin(80_000, true, false)], 79_300);
        let err = block_on(make(&kv, &node, ID, request())).unwrap_err();
        assert!(matches!(
            err.reason(),
            OnchainSendReason::DirectVersionExhausted
        ));
        assert_eq!(err.kind(), ErrorKind::Internal);
        assert_eq!(node.fake().direct_asked, Vec::new());
        assert_eq!(read(&kv, ID), exhausted);
    }

    fn bump(
        kv: &KvStore,
        node: &FakeNode,
        id: OnchainSendId,
        rate: u64,
    ) -> Result<OnchainPayment, BumpOnchainError> {
        let bumper = Bumper {
            activity: ActivityStore::new(kv.clone()),
            detached: DetachedTasks::default(),
            kv: kv.clone(),
            node: node.clone(),
        };
        let slot = SpliceSlot::default();
        block_on(async {
            bumper
                .bump_on(
                    &Handle::current(),
                    &slot,
                    WAIT,
                    id,
                    SatPerKvb::new(rate.saturating_mul(1_000)).unwrap(),
                )
                .await
        })
    }

    fn seed_direct_confirming(kv: &KvStore, version: u32, next: u32, tx_byte: u8) -> OnchainSend {
        let stored = OnchainSend {
            request: request(),
            attempt: Attempt {
                estimate: ESTIMATE,
                kind: AttemptKind::Direct { version },
                built: Some(crate::onchain_sends::Built {
                    amount: Sat(50_000),
                    fee: Sat(700),
                }),
            },
            next_direct_version: next,
            replaced: Vec::new(),
            recorded: Recorded::Signed(crate::onchain_sends::SignedRecord::one(
                crate::onchain_sends::SignedVersion {
                    txid: Txid::from_byte_array([tx_byte; 32]),
                    cost: Some(tender_core::onchain_send::Cost {
                        fee: Sat(700),
                        rate: ESTIMATE,
                    }),
                },
            )),
        };
        let held = block_on(kv.lock_onchain_send(ID, patience())).unwrap();
        block_on(kv.write_onchain_send(&held, &stored)).unwrap();
        stored
    }

    fn seed_splice_confirming(kv: &KvStore, uid: UserSpliceId, recorded: Recorded) -> OnchainSend {
        let stored = OnchainSend {
            request: request(),
            attempt: Attempt {
                estimate: ESTIMATE,
                kind: AttemptKind::SpliceOut(uid),
                built: None,
            },
            next_direct_version: 0,
            replaced: Vec::new(),
            recorded,
        };
        let held = block_on(kv.lock_onchain_send(ID, patience())).unwrap();
        block_on(kv.write_onchain_send(&held, &stored)).unwrap();
        stored
    }

    #[test]
    fn bump_onchain_refuses_not_found_non_confirming_and_corrupt_records() {
        let (memory, kv) = store();
        let node = FakeNode::over(Ldk::default());
        assert!(matches!(
            bump(&kv, &node, ID, 10).unwrap_err().reason(),
            BumpOnchainReason::NotFound
        ));

        let uid = UserSpliceId(1);
        seed_splice_confirming(&kv, uid, Recorded::Negotiating);
        assert!(matches!(
            bump(&kv, &node, ID, 10).unwrap_err().reason(),
            BumpOnchainReason::NotConfirming { .. }
        ));

        seed_splice_confirming(&kv, uid, Recorded::Failed(OnchainSendFailure::Refused));
        assert!(matches!(
            bump(&kv, &node, ID, 10).unwrap_err().reason(),
            BumpOnchainReason::NotConfirming { .. }
        ));

        let direct = seed_direct_confirming(&kv, 0, 1, 7);
        node.set(|fake| {
            fake.ldk.tx_statuses.insert(
                Txid::from_byte_array([7; 32]),
                OnchainTxStatus::Confirmed {
                    height: 100,
                    block_hash: BlockHash::all_zeros(),
                    confirmations: 1,
                },
            );
        });
        assert!(matches!(
            bump(&kv, &node, ID, 10).unwrap_err().reason(),
            BumpOnchainReason::NotConfirming { .. }
        ));

        node.set(|fake| {
            fake.ldk.tx_statuses.insert(
                Txid::from_byte_array([7; 32]),
                OnchainTxStatus::Conflicted {
                    height: 100,
                    by: Txid::from_byte_array([88; 32]),
                },
            );
        });
        assert!(matches!(
            bump(&kv, &node, ID, 10).unwrap_err().reason(),
            BumpOnchainReason::NotConfirming { .. }
        ));

        let mut pending_corrupt = direct;
        pending_corrupt.next_direct_version = 2;
        if let Recorded::Signed(signed) = &mut pending_corrupt.recorded {
            signed.pending_direct_bump = Some(1);
        }
        let held = block_on(kv.lock_onchain_send(ID, patience())).unwrap();
        block_on(kv.write_onchain_send(&held, &pending_corrupt)).unwrap();
        drop(held);
        node.set(|fake| {
            fake.ldk.tx_statuses.clear();
            fake.ldk
                .prepared
                .insert(op_id(ID, 1), Ok(PreparedState::Corrupt));
        });
        assert!(matches!(
            bump(&kv, &node, ID, 10).unwrap_err().reason(),
            BumpOnchainReason::Unread(SettleError::CorruptPrepared { id, version: 1 })
                if *id == ID
        ));

        memory
            .write(
                crate::kv::PRIMARY,
                crate::kv::ONCHAIN_PAYMENTS_SECONDARY,
                &ID.to_string(),
                vec![0],
            )
            .unwrap();
        assert!(matches!(
            bump(&kv, &node, ID, 10).unwrap_err().reason(),
            BumpOnchainReason::Unread(SettleError::Kv(KvError::CorruptRecord { .. }))
        ));
    }

    #[test]
    fn bump_onchain_direct_without_a_built_amount_is_not_bumpable() {
        let (_, kv) = store();
        let node = FakeNode::over(Ldk::default());
        let mut unbuilt = seed_direct_confirming(&kv, 0, 1, 7);
        unbuilt.attempt.built = None;
        let held = block_on(kv.lock_onchain_send(ID, patience())).unwrap();
        block_on(kv.write_onchain_send(&held, &unbuilt)).unwrap();
        drop(held);

        let err = bump(&kv, &node, ID, 10).unwrap_err();
        assert!(matches!(
            err.reason(),
            BumpOnchainReason::NotBumpable { .. }
        ));
        assert_eq!(node.fake().direct_bump_asked, []);
        assert_eq!(read(&kv, ID), unbuilt);
    }

    #[test]
    fn bump_onchain_direct_prepares_persists_broadcasts_and_handles_skip() {
        let (_, kv) = store();
        let mut events = kv.onchain_sends.attach_events();
        let node = FakeNode::over(Ldk::default());
        let seeded = seed_direct_confirming(&kv, 0, 1, 7);
        let prepared = direct_prepared(9, 50_000, 1_400, FeeRate::from_sat_per_kwu(2_500));
        node.set(|fake| fake.direct_bump_answer = DirectBumpAnswer::Prepared(prepared));

        let after = bump(&kv, &node, ID, 10).unwrap();
        assert_eq!(
            node.fake().direct_bump_recipients,
            vec![(seeded.request.address, Sat(50_000))]
        );
        assert_eq!(
            after.state,
            OnchainSendState::Signed(SignedSend {
                state: SignedState::Confirming,
                version: crate::onchain_sends::SignedVersion {
                    txid: prepared.txid,
                    cost: Some(tender_core::onchain_send::Cost {
                        fee: Sat(1_400),
                        rate: FeeRate::from_sat_per_kwu(2_500),
                    }),
                },
            })
        );
        assert_eq!(node.fake().direct_broadcasts, vec![op_id(ID, 1)]);
        assert_eq!(
            events.try_recv(),
            Ok(OnchainSendEvent::Confirming {
                id: ID,
                txid: prepared.txid,
            })
        );
        let stored = read(&kv, ID);
        assert_eq!(stored.pending_direct_bump(), None);
        assert_eq!(stored.latest_direct_bump_for_test(), Some(1));
        assert_eq!(stored.next_direct_version, 2);

        let (_, kv) = store();
        let node = FakeNode::over(Ldk::default());
        seed_direct_confirming(&kv, 0, 1, 7);
        node.set(|fake| {
            fake.direct_bump_answer = DirectBumpAnswer::Prepared(prepared);
            fake.direct_broadcast_outcome = Some(PreparedBroadcastOutcome::Skipped {
                txid: prepared.txid,
            });
            fake.direct_confirm_on_broadcast = Some(Txid::from_byte_array([7; 32]));
        });
        let skipped = bump(&kv, &node, ID, 10).unwrap();
        assert!(matches!(
            skipped.state,
            OnchainSendState::Signed(SignedSend {
                state: SignedState::Confirmed { .. },
                version,
            }) if version.txid == Txid::from_byte_array([7; 32])
        ));
    }

    #[test]
    fn bump_onchain_direct_refusals_clear_pending_and_failures_keep_it() {
        for (answer, check) in [
            (DirectBumpAnswer::TooLow(3_000), "too_low"),
            (
                DirectBumpAnswer::Refuses(NodeError::InsufficientFunds),
                "funds",
            ),
            (
                DirectBumpAnswer::Refuses(NodeError::InvalidFeeRate),
                "funds",
            ),
        ] {
            let (_, kv) = store();
            let node = FakeNode::over(Ldk::default());
            seed_direct_confirming(&kv, 0, 1, 7);
            node.set(|fake| fake.direct_bump_answer = answer);
            let err = bump(&kv, &node, ID, 10).unwrap_err();
            match check {
                "too_low" => assert!(matches!(
                    err.reason(),
                    BumpOnchainReason::FeeRateBelowMinimum { min, .. }
                        if *min == FeeRate::from_sat_per_kwu(3_000)
                )),
                _ => assert!(matches!(
                    err.reason(),
                    BumpOnchainReason::InsufficientFunds { .. }
                )),
            }
            assert_eq!(read(&kv, ID).pending_direct_bump(), None);
        }

        let (_, kv) = store();
        let node = FakeNode::over(Ldk::default());
        seed_direct_confirming(&kv, 0, 1, 7);
        node.set(|fake| fake.has_unresolved_close = true);
        assert!(matches!(
            bump(&kv, &node, ID, 10).unwrap_err().reason(),
            BumpOnchainReason::CloseUnresolved
        ));
        assert_eq!(node.fake().direct_bump_asked, []);
        node.set(|fake| fake.has_unresolved_close = false);
        assert!(matches!(
            bump(&kv, &node, ID, u64::MAX).unwrap_err().reason(),
            BumpOnchainReason::InsufficientFunds { .. }
        ));
        assert_eq!(node.fake().direct_bump_asked, []);

        let (_, kv) = store();
        let node = FakeNode::over(Ldk::default());
        seed_direct_confirming(&kv, u32::MAX - 1, u32::MAX, 7);
        let err = bump(&kv, &node, ID, 10).unwrap_err();
        assert!(matches!(
            err.reason(),
            BumpOnchainReason::DirectVersionExhausted
        ));
        assert_eq!(err.kind(), ErrorKind::Internal);

        let (_, kv) = store();
        let node = FakeNode::over(Ldk::default());
        seed_direct_confirming(&kv, 0, 1, 7);
        let stop = FailStop {
            operation: tender_ldk_engine::FailStopOperation::PreparedOnchainTxWrite,
            record: tender_ldk_engine::FailStopRecord::Wallet,
            cause: tender_ldk_engine::FailStopCause::Cancelled,
        };
        node.set(|fake| {
            fake.direct_bump_answer = DirectBumpAnswer::Refuses(NodeError::FailStopped);
            fake.stops_with = Some(stop.clone());
        });
        assert!(matches!(
            bump(&kv, &node, ID, 10).unwrap_err().reason(),
            BumpOnchainReason::FailStopped(_)
        ));
        assert_eq!(read(&kv, ID).pending_direct_bump(), Some(1));

        let prepared = direct_prepared(9, 50_000, 1_400, FeeRate::from_sat_per_kwu(2_500));
        for panic_answer in [
            DirectBumpAnswer::Panics,
            DirectBumpAnswer::PreparedAndPanics(prepared),
        ] {
            let (_, kv) = store();
            let node = FakeNode::over(Ldk::default());
            seed_direct_confirming(&kv, 0, 1, 7);
            node.set(|fake| fake.direct_bump_answer = panic_answer);
            assert!(matches!(
                bump(&kv, &node, ID, 10).unwrap_err().reason(),
                BumpOnchainReason::Lost(_)
            ));
            assert_eq!(read(&kv, ID).pending_direct_bump(), Some(1));
        }
    }

    #[test]
    fn bump_onchain_filters_dead_splice_txid_and_refuses_dual_signed_or_roundless() {
        let (_, kv) = store();
        let old_splice = UserSpliceId(11);
        let mut mixed = seed_direct_confirming(&kv, 0, 1, 7);
        mixed.replaced.push(old_splice);
        let splice_view = Ldk {
            rounds: vec![(old_splice, round(5, Signed))],
            ..Ldk::default()
        }
        .splices(&[old_splice]);
        mixed = mixed.with_signed_rounds(&splice_view);
        let held = block_on(kv.lock_onchain_send(ID, patience())).unwrap();
        block_on(kv.write_onchain_send(&held, &mixed)).unwrap();
        drop(held);

        // Dual-signed (direct built + signed splice round) refused with NotBumpable.
        let dual_node = FakeNode::over(Ldk {
            rounds: vec![(old_splice, round(5, Signed))],
            ..Ldk::default()
        });
        assert!(matches!(
            bump(&kv, &dual_node, ID, 10).unwrap_err().reason(),
            BumpOnchainReason::NotBumpable { .. }
        ));

        // Dead replaced splice round is filtered out of replaces_txids on direct bump.
        let dead_node = FakeNode::over(Ldk {
            rounds: vec![(old_splice, round(5, Dead))],
            ..Ldk::default()
        });
        let _ = bump(&kv, &dead_node, ID, 10).unwrap();
        let asked = &dead_node.fake().direct_bump_asked;
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].1, vec![Txid::from_byte_array([7; 32])]);

        // Stored splice version with no signed rounds refused with NotBumpable.
        let (_, kv) = store();
        seed_splice_confirming(
            &kv,
            UserSpliceId(1),
            Recorded::Signed(crate::onchain_sends::SignedRecord::one(
                crate::onchain_sends::SignedVersion {
                    txid: Txid::from_byte_array([7; 32]),
                    cost: None,
                },
            )),
        );
        let roundless = FakeNode::over(Ldk {
            rounds: vec![(UserSpliceId(1), round(7, Dead))],
            ..Ldk::default()
        });
        assert!(matches!(
            bump(&kv, &roundless, ID, 10).unwrap_err().reason(),
            BumpOnchainReason::NotBumpable { .. }
        ));
    }

    #[test]
    fn bump_onchain_splice_materializes_before_negotiated_and_pops_on_clean_refusals() {
        let uid = UserSpliceId(1);
        let (_, kv) = store();
        seed_splice_confirming(&kv, uid, Recorded::Negotiating);
        let node = FakeNode::over(Ldk {
            channels: vec![channel(vec![candidate(uid, negotiated(7))])],
            rounds: vec![(uid, round(7, Signed))],
            ..Ldk::default()
        });
        let after = bump(&kv, &node, ID, 10).unwrap();
        assert!(matches!(
            after.state,
            OnchainSendState::Signed(SignedSend {
                state: SignedState::Confirming,
                ..
            })
        ));
        let stored = read(&kv, ID);
        assert_eq!(stored.bump_splices().len(), 1);
        assert_eq!(node.fake().bump_asked.len(), 1);
        assert_eq!(node.fake().bump_asked[0].1, vec![uid]);
        assert_eq!(node.fake().bump_asked[0].3, stored.bump_splices()[0]);
        assert_eq!(
            after.bump_id,
            Some(public_bump_id(stored.bump_splices()[0]))
        );

        for (answer, kind) in [
            (SpliceBumpAnswer::FeeRateTooLow(3_000), "too_low"),
            (SpliceBumpAnswer::NegotiationInProgress, "in_progress"),
            (SpliceBumpAnswer::NotBumpable, "not_bumpable"),
            (
                SpliceBumpAnswer::Refuses(NodeError::InsufficientFunds),
                "funds",
            ),
            (
                SpliceBumpAnswer::Refuses(NodeError::ChannelSplicingFailed),
                "splice_err",
            ),
        ] {
            let (_, kv) = store();
            seed_splice_confirming(&kv, uid, Recorded::Negotiating);
            let node = FakeNode::over(Ldk {
                channels: vec![channel(vec![candidate(uid, negotiated(7))])],
                rounds: vec![(uid, round(7, Signed))],
                ..Ldk::default()
            });
            node.set(|fake| fake.bump_answer = answer);
            let err = bump(&kv, &node, ID, 10).unwrap_err();
            match kind {
                "too_low" => assert!(matches!(
                    err.reason(),
                    BumpOnchainReason::FeeRateBelowMinimum { .. }
                )),
                "in_progress" => assert!(matches!(
                    err.reason(),
                    BumpOnchainReason::BumpInProgress { .. }
                )),
                "not_bumpable" => assert!(matches!(
                    err.reason(),
                    BumpOnchainReason::NotBumpable { .. }
                )),
                "funds" => assert!(matches!(
                    err.reason(),
                    BumpOnchainReason::InsufficientFunds { .. }
                )),
                _ => assert!(matches!(
                    err.reason(),
                    BumpOnchainReason::CannotBumpSplice { .. }
                )),
            }
            assert_eq!(read(&kv, ID).bump_splices(), []);
        }
    }

    #[test]
    #[expect(clippy::too_many_lines, reason = "one scenario per bump outcome")]
    fn bump_onchain_splice_keeps_id_on_unknown_and_enforces_channel_and_cap_guards() {
        let uid = UserSpliceId(1);
        let ready_ldk = || Ldk {
            channels: vec![channel(vec![candidate(uid, negotiated(7))])],
            rounds: vec![(uid, round(7, Signed))],
            ..Ldk::default()
        };

        let (_, kv) = store();
        seed_splice_confirming(&kv, uid, Recorded::Negotiating);
        let node = FakeNode::over(ready_ldk());
        node.set(|fake| fake.bump_answer = SpliceBumpAnswer::TakesAndRefuses);
        let taken = bump(&kv, &node, ID, 10).unwrap();
        let stored = read(&kv, ID);
        assert_eq!(stored.bump_splices().len(), 1);
        assert_eq!(
            taken.bump_id,
            Some(public_bump_id(stored.bump_splices()[0]))
        );

        let (_, kv) = store();
        seed_splice_confirming(&kv, uid, Recorded::Negotiating);
        let node = FakeNode::over(ready_ldk());
        let stop = FailStop {
            operation: tender_ldk_engine::FailStopOperation::OwnedLockWrite,
            record: tender_ldk_engine::FailStopRecord::Wallet,
            cause: tender_ldk_engine::FailStopCause::Cancelled,
        };
        node.set(|fake| {
            fake.bump_answer = SpliceBumpAnswer::Refuses(NodeError::FailStopped);
            fake.stops_with = Some(stop);
        });
        assert!(matches!(
            bump(&kv, &node, ID, 10).unwrap_err().reason(),
            BumpOnchainReason::FailStopped(_)
        ));
        assert_eq!(read(&kv, ID).bump_splices().len(), 1);

        let (_, kv) = store();
        seed_splice_confirming(&kv, uid, Recorded::Negotiating);
        let node = FakeNode::over(ready_ldk());
        node.set(|fake| fake.bump_answer = SpliceBumpAnswer::Panics);
        assert!(matches!(
            bump(&kv, &node, ID, 10).unwrap_err().reason(),
            BumpOnchainReason::Lost(_)
        ));
        assert_eq!(read(&kv, ID).bump_splices().len(), 1);

        let mut offline_ch = channel(vec![candidate(uid, negotiated(7))]);
        offline_ch.is_usable = false;
        let offline = FakeNode::over(Ldk {
            channels: vec![offline_ch],
            rounds: vec![(uid, round(7, Signed))],
            ..Ldk::default()
        });
        let (_, kv) = store();
        seed_splice_confirming(&kv, uid, Recorded::Negotiating);
        assert!(matches!(
            bump(&kv, &offline, ID, 10).unwrap_err().reason(),
            BumpOnchainReason::Offline
        ));

        let mut closing_ch = channel(vec![candidate(uid, negotiated(7))]);
        closing_ch.channel_shutdown_state = Some(ChannelShutdownState::NegotiatingClosingFee);
        let closing = FakeNode::over(Ldk {
            channels: vec![closing_ch],
            rounds: vec![(uid, round(7, Signed))],
            ..Ldk::default()
        });
        assert!(matches!(
            bump(&kv, &closing, ID, 10).unwrap_err().reason(),
            BumpOnchainReason::ChannelUnusable
        ));

        let busy = FakeNode::over(Ldk {
            channels: vec![channel(vec![
                candidate(uid, negotiated(7)),
                candidate(UserSpliceId(2), SpliceCandidateStatus::WaitingOnQuiescence),
            ])],
            rounds: vec![(uid, round(7, Signed))],
            ..Ldk::default()
        });
        assert!(matches!(
            bump(&kv, &busy, ID, 10).unwrap_err().reason(),
            BumpOnchainReason::BumpInProgress { .. }
        ));

        let no_cand = FakeNode::over(Ldk {
            channels: vec![usable_channel()],
            rounds: vec![(uid, round(7, Signed))],
            ..Ldk::default()
        });
        assert!(matches!(
            bump(&kv, &no_cand, ID, 10).unwrap_err().reason(),
            BumpOnchainReason::NotBumpable { .. }
        ));

        let (_, kv) = store();
        let mut full_record =
            crate::onchain_sends::SignedRecord::one(crate::onchain_sends::SignedVersion {
                txid: Txid::from_byte_array([7; 32]),
                cost: None,
            });
        full_record.bump_splices = (100..100 + MAX_BUMP_SPLICES as u128)
            .map(UserSpliceId)
            .collect();
        seed_splice_confirming(&kv, uid, Recorded::Signed(full_record));
        let ready = FakeNode::over(ready_ldk());
        assert!(matches!(
            bump(&kv, &ready, ID, 10).unwrap_err().reason(),
            BumpOnchainReason::NotBumpable { .. }
        ));
    }

    fn signed_conflicted_round(tx_byte: u8, by_byte: u8) -> tender_ldk_engine::SpliceOutRound {
        tender_ldk_engine::SpliceOutRound {
            state: Signed,
            ..conflicted_round(tx_byte, by_byte)
        }
    }

    #[test]
    fn bump_onchain_splice_refreshes_and_persists_prior_and_self_signed_rounds() {
        let s0 = UserSpliceId(1);
        let b1 = UserSpliceId(2);
        let t0 = Txid::from_byte_array([7; 32]);
        let t1 = Txid::from_byte_array([8; 32]);
        let t2 = Txid::from_byte_array([9; 32]);

        for answer in [SpliceBumpAnswer::Bumped, SpliceBumpAnswer::TakesAndRefuses] {
            for b2_also_signs in [false, true] {
                let (_, kv) = store();
                let mut record =
                    crate::onchain_sends::SignedRecord::one(crate::onchain_sends::SignedVersion {
                        txid: t0,
                        cost: None,
                    });
                record.bump_splices.push(b1);
                seed_splice_confirming(&kv, s0, Recorded::Signed(record));
                let node = FakeNode::over(Ldk {
                    channels: vec![channel(vec![candidate(s0, negotiated(7))])],
                    rounds: vec![(s0, round(7, Signed))],
                    ..Ldk::default()
                });
                node.set(|fake| {
                    fake.bump_answer = answer.clone();
                    fake.on_bump = Some(Box::new(move |ldk, b2| {
                        ldk.rounds.push((b1, round(8, Signed)));
                        let mut candidates =
                            vec![candidate(s0, negotiated(7)), candidate(b1, negotiated(8))];
                        if b2_also_signs {
                            ldk.rounds.push((b2, round(9, Signed)));
                            candidates.push(candidate(b2, negotiated(9)));
                        }
                        ldk.channels = vec![channel(candidates)];
                    }));
                });

                let handover = bump(&kv, &node, ID, 10).unwrap();
                let stored = read(&kv, ID);
                let b2 = *stored.bump_splices().last().unwrap();
                assert_eq!(handover.bump_id, Some(public_bump_id(b2)));
                assert!(
                    matches!(
                        handover.state,
                        OnchainSendState::Signed(SignedSend {
                            state: SignedState::Confirming,
                            version,
                        }) if version.txid == t1
                    ),
                    "{answer:?} b2_also_signs={b2_also_signs}: {handover:?}"
                );

                let read_back = block_on(kv.onchain_payment(ID, &oracle(&node)))
                    .unwrap()
                    .unwrap();
                let expected_read_txid = if b2_also_signs { t2 } else { t1 };
                assert!(
                    matches!(
                        read_back.state,
                        OnchainSendState::Signed(SignedSend {
                            state: SignedState::Confirming,
                            version,
                        }) if version.txid == expected_read_txid
                    ),
                    "{answer:?} b2_also_signs={b2_also_signs}: {read_back:?}"
                );
            }
        }
    }

    #[test]
    fn bump_onchain_splice_reports_confirmed_bump_on_refresh() {
        let s0 = UserSpliceId(1);
        let b1 = UserSpliceId(2);
        let t0 = Txid::from_byte_array([7; 32]);
        let t2 = Txid::from_byte_array([9; 32]);

        for answer in [SpliceBumpAnswer::Bumped, SpliceBumpAnswer::TakesAndRefuses] {
            let (_, kv) = store();
            let mut record =
                crate::onchain_sends::SignedRecord::one(crate::onchain_sends::SignedVersion {
                    txid: t0,
                    cost: None,
                });
            record.bump_splices.push(b1);
            seed_splice_confirming(&kv, s0, Recorded::Signed(record));
            let node = FakeNode::over(Ldk {
                channels: vec![channel(vec![candidate(s0, negotiated(7))])],
                rounds: vec![(s0, round(7, Signed))],
                ..Ldk::default()
            });
            node.set(|fake| {
                fake.bump_answer = answer.clone();
                fake.on_bump = Some(Box::new(move |ldk, b2| {
                    ldk.rounds = vec![
                        (s0, signed_conflicted_round(7, 9)),
                        (b1, signed_conflicted_round(8, 9)),
                        (b2, confirmed_round(9)),
                    ];
                }));
            });
            let handover = bump(&kv, &node, ID, 10).unwrap();
            let stored = read(&kv, ID);
            let b2 = *stored.bump_splices().last().unwrap();
            assert_eq!(handover.bump_id, Some(public_bump_id(b2)));
            assert!(
                matches!(
                    handover.state,
                    OnchainSendState::Signed(SignedSend {
                        state: SignedState::Confirmed { confirmations, .. },
                        version,
                    }) if confirmations.get() == 1 && version.txid == t2
                ),
                "{answer:?}: {handover:?}"
            );
            let read_back = block_on(kv.onchain_payment(ID, &oracle(&node)))
                .unwrap()
                .unwrap();
            assert!(
                matches!(
                    read_back.state,
                    OnchainSendState::Signed(SignedSend {
                        state: SignedState::Confirmed { confirmations, .. },
                        version,
                    }) if confirmations.get() == 1 && version.txid == t2
                ),
                "{answer:?}: {read_back:?}"
            );
        }
    }

    #[test]
    fn bump_onchain_splice_returns_conflicted_when_foreign_tx_beats_all_rounds() {
        let s0 = UserSpliceId(1);
        let b1 = UserSpliceId(2);
        let t0 = Txid::from_byte_array([7; 32]);

        for answer in [SpliceBumpAnswer::Bumped, SpliceBumpAnswer::TakesAndRefuses] {
            let (_, kv) = store();
            let mut record =
                crate::onchain_sends::SignedRecord::one(crate::onchain_sends::SignedVersion {
                    txid: t0,
                    cost: None,
                });
            record.bump_splices.push(b1);
            seed_splice_confirming(&kv, s0, Recorded::Signed(record));
            let node = FakeNode::over(Ldk {
                channels: vec![channel(vec![candidate(s0, negotiated(7))])],
                rounds: vec![(s0, round(7, Signed))],
                ..Ldk::default()
            });
            node.set(|fake| {
                fake.bump_answer = answer.clone();
                fake.on_bump = Some(Box::new(move |ldk, b2| {
                    ldk.rounds = vec![
                        (s0, signed_conflicted_round(7, 0xfe)),
                        (b1, signed_conflicted_round(8, 0xfe)),
                        (b2, signed_conflicted_round(9, 0xfe)),
                    ];
                }));
            });
            let handover = bump(&kv, &node, ID, 10).unwrap();
            assert!(
                matches!(
                    handover.state,
                    OnchainSendState::Signed(SignedSend {
                        state: SignedState::Conflicted,
                        ..
                    })
                ),
                "{answer:?}: {handover:?}"
            );
            let read_back = block_on(kv.onchain_payment(ID, &oracle(&node)))
                .unwrap()
                .unwrap();
            assert!(
                matches!(
                    read_back.state,
                    OnchainSendState::Signed(SignedSend {
                        state: SignedState::Conflicted,
                        ..
                    })
                ),
                "{answer:?}: {read_back:?}"
            );
        }
    }

    #[test]
    fn bump_onchain_splice_handles_torn_read_where_bump_signs_after_per_id_summary() {
        let s0 = UserSpliceId(1);
        let b1 = UserSpliceId(2);
        let t0 = Txid::from_byte_array([7; 32]);
        let t1 = Txid::from_byte_array([8; 32]);
        let t2 = Txid::from_byte_array([9; 32]);

        for answer in [SpliceBumpAnswer::Bumped, SpliceBumpAnswer::TakesAndRefuses] {
            let (_, kv) = store();
            let mut record =
                crate::onchain_sends::SignedRecord::one(crate::onchain_sends::SignedVersion {
                    txid: t0,
                    cost: None,
                });
            record.bump_splices.push(b1);
            seed_splice_confirming(&kv, s0, Recorded::Signed(record));
            let node = FakeNode::over(Ldk {
                channels: vec![channel(vec![candidate(s0, negotiated(7))])],
                rounds: vec![(s0, round(7, Signed))],
                ..Ldk::default()
            });
            node.set(|fake| {
                fake.bump_answer = answer.clone();
                fake.on_bump = Some(Box::new(move |ldk, b2| {
                    ldk.rounds.push((b1, round(8, Signed)));
                    ldk.rounds_on_combined_only.push((b2, round(9, Signed)));
                    ldk.channels = vec![channel(vec![
                        candidate(s0, negotiated(7)),
                        candidate(b1, negotiated(8)),
                        candidate(b2, negotiated(9)),
                    ])];
                }));
            });

            let handover = bump(&kv, &node, ID, 10).unwrap();
            let stored = read(&kv, ID);
            let b2 = *stored.bump_splices().last().unwrap();
            assert_eq!(handover.bump_id, Some(public_bump_id(b2)));
            assert!(
                matches!(
                    handover.state,
                    OnchainSendState::Signed(SignedSend {
                        state: SignedState::Confirming,
                        version,
                    }) if version.txid == t1
                ),
                "{answer:?}: {handover:?}"
            );

            let read_back = block_on(kv.onchain_payment(ID, &oracle(&node)))
                .unwrap()
                .unwrap();
            assert!(
                matches!(
                    read_back.state,
                    OnchainSendState::Signed(SignedSend {
                        state: SignedState::Confirming,
                        version,
                    }) if version.txid == t2
                ),
                "{answer:?}: {read_back:?}"
            );
        }
    }

    #[test]
    fn bump_onchain_splice_handles_confirmation_between_full_and_prior_refresh() {
        let s0 = UserSpliceId(1);
        let b1 = UserSpliceId(2);
        let t0 = Txid::from_byte_array([7; 32]);
        let t2 = Txid::from_byte_array([9; 32]);

        for answer in [SpliceBumpAnswer::Bumped, SpliceBumpAnswer::TakesAndRefuses] {
            let (_, kv) = store();
            let mut record =
                crate::onchain_sends::SignedRecord::one(crate::onchain_sends::SignedVersion {
                    txid: t0,
                    cost: None,
                });
            record.bump_splices.push(b1);
            seed_splice_confirming(&kv, s0, Recorded::Signed(record));
            let node = FakeNode::over(Ldk {
                channels: vec![channel(vec![candidate(s0, negotiated(7))])],
                rounds: vec![(s0, round(7, Signed))],
                ..Ldk::default()
            });
            let bump_id_slot = Arc::new(Mutex::new(None));
            let bump_id_for_bump = Arc::clone(&bump_id_slot);
            let bump_id_for_view = Arc::clone(&bump_id_slot);
            node.set(|fake| {
                fake.bump_answer = answer.clone();
                fake.on_bump = Some(Box::new(move |ldk, b2| {
                    *bump_id_for_bump.lock().unwrap() = Some(b2);
                    ldk.rounds = vec![
                        (s0, round(7, Signed)),
                        (b1, round(8, Signed)),
                        (b2, round(9, Signed)),
                    ];
                }));
                fake.on_view = Some(Box::new(move |ldk, query| {
                    if let Some(b2) = *bump_id_for_view.lock().unwrap()
                        && !query.user_splice_ids.contains(&b2)
                    {
                        ldk.rounds = vec![
                            (s0, signed_conflicted_round(7, 9)),
                            (b1, signed_conflicted_round(8, 9)),
                            (b2, confirmed_round(9)),
                        ];
                    }
                }));
            });

            let handover = bump(&kv, &node, ID, 10).unwrap();
            let stored = read(&kv, ID);
            let b2 = *stored.bump_splices().last().unwrap();
            assert_eq!(handover.bump_id, Some(public_bump_id(b2)));
            assert!(
                matches!(
                    handover.state,
                    OnchainSendState::Signed(SignedSend {
                        state: SignedState::Confirmed { confirmations, .. },
                        version,
                    }) if confirmations.get() == 1 && version.txid == t2
                ),
                "{answer:?}: {handover:?}"
            );
            let read_back = block_on(kv.onchain_payment(ID, &oracle(&node)))
                .unwrap()
                .unwrap();
            assert!(
                matches!(
                    read_back.state,
                    OnchainSendState::Signed(SignedSend {
                        state: SignedState::Confirmed { confirmations, .. },
                        version,
                    }) if confirmations.get() == 1 && version.txid == t2
                ),
                "{answer:?}: {read_back:?}"
            );
        }
    }

    #[test]
    fn bump_onchain_splice_preserves_bump_id_and_refusal_when_baseline_refresh_fails() {
        let s0 = UserSpliceId(1);
        let b1 = UserSpliceId(2);
        let t0 = Txid::from_byte_array([7; 32]);

        for answer in [SpliceBumpAnswer::Bumped, SpliceBumpAnswer::TakesAndRefuses] {
            let (_, kv) = store();
            seed_splice_confirming(&kv, s0, Recorded::Negotiating);
            let node = FakeNode::over(Ldk {
                channels: vec![channel(vec![candidate(s0, negotiated(7))])],
                rounds: vec![(s0, round(7, Signed))],
                ..Ldk::default()
            });
            node.set(|fake| {
                fake.bump_answer = answer.clone();
                fake.view_error_after_bump = Some(NodeError::PersistenceFailed);
            });
            let err = bump(&kv, &node, ID, 10).unwrap_err();
            assert_eq!(read(&kv, ID).bump_splices().len(), 1);
            match answer {
                SpliceBumpAnswer::Bumped => assert!(
                    matches!(
                        err.reason(),
                        BumpOnchainReason::Unread(SettleError::Prepared {
                            source: NodeError::PersistenceFailed,
                            ..
                        })
                    ),
                    "{err:?}"
                ),
                SpliceBumpAnswer::TakesAndRefuses => assert!(
                    matches!(
                        err.reason(),
                        BumpOnchainReason::Unsettled {
                            source: SettleError::Prepared {
                                source: NodeError::PersistenceFailed,
                                ..
                            },
                            why,
                        } if matches!(
                            **why,
                            BumpOnchainReason::CannotBumpSplice {
                                source: NodeError::ChannelSplicingFailed,
                                ..
                            }
                        )
                    ),
                    "{err:?}"
                ),
                _ => unreachable!(),
            }

            let memory = Arc::new(Memory::default());
            let seed_kv = interleaved(&memory, usize::MAX);
            let mut record =
                crate::onchain_sends::SignedRecord::one(crate::onchain_sends::SignedVersion {
                    txid: t0,
                    cost: None,
                });
            record.bump_splices.push(b1);
            seed_splice_confirming(&seed_kv, s0, Recorded::Signed(record));
            let node = FakeNode::over(Ldk {
                channels: vec![channel(vec![candidate(s0, negotiated(7))])],
                rounds: vec![(s0, round(7, Signed))],
                ..Ldk::default()
            });
            node.set(|fake| {
                fake.bump_answer = answer.clone();
                fake.on_bump = Some(Box::new(move |ldk, _| {
                    ldk.rounds.push((b1, round(8, Signed)));
                }));
            });
            let fail_refresh_write = interleaved(&memory, 1);
            let err = bump(&fail_refresh_write, &node, ID, 10).unwrap_err();
            assert_eq!(read(&seed_kv, ID).bump_splices().len(), 2);
            match answer {
                SpliceBumpAnswer::Bumped => assert!(
                    matches!(
                        err.reason(),
                        BumpOnchainReason::Unread(SettleError::Kv(KvError::Io { .. }))
                    ),
                    "{err:?}"
                ),
                SpliceBumpAnswer::TakesAndRefuses => assert!(
                    matches!(
                        err.reason(),
                        BumpOnchainReason::Unsettled {
                            source: SettleError::Kv(KvError::Io { .. }),
                            why,
                        } if matches!(
                            **why,
                            BumpOnchainReason::CannotBumpSplice {
                                source: NodeError::ChannelSplicingFailed,
                                ..
                            }
                        )
                    ),
                    "{err:?}"
                ),
                _ => unreachable!(),
            }
        }
    }

    #[test]
    fn bump_onchain_handles_invalid_payment_id_slot_taken_and_confirmed_candidate() {
        let (_, kv) = store();
        let node = FakeNode::over(Ldk::default());
        seed_direct_confirming(&kv, 0, 1, 7);
        node.set(|fake| {
            fake.direct_bump_answer = DirectBumpAnswer::Refuses(NodeError::InvalidPaymentId);
        });
        assert!(matches!(
            bump(&kv, &node, ID, 10).unwrap_err().reason(),
            BumpOnchainReason::CannotBumpDirect {
                source: NodeError::InvalidPaymentId,
                ..
            }
        ));
        assert_eq!(read(&kv, ID).pending_direct_bump(), None);

        let (_, kv) = store();
        let node = FakeNode::over(Ldk::default());
        seed_direct_confirming(&kv, 0, 1, 7);
        node.set(|fake| {
            fake.direct_bump_answer = DirectBumpAnswer::ConfirmsAndRefuses(
                Txid::from_byte_array([7; 32]),
                NodeError::InvalidPaymentId,
            );
        });
        assert!(matches!(
            bump(&kv, &node, ID, 10).unwrap_err().reason(),
            BumpOnchainReason::NotConfirming { .. }
        ));
        assert_eq!(read(&kv, ID).pending_direct_bump(), None);

        let slot = SpliceSlot::default();
        let guard = block_on(slot.start());
        let bumper = Bumper {
            activity: ActivityStore::new(kv.clone()),
            detached: DetachedTasks::default(),
            kv: kv.clone(),
            node: FakeNode::over(Ldk::default()),
        };
        let err = block_on(async {
            bumper
                .bump_on(
                    &Handle::current(),
                    &slot,
                    Duration::from_millis(10),
                    ID,
                    SatPerKvb::new(10_000).unwrap(),
                )
                .await
        })
        .unwrap_err();
        assert!(matches!(err.reason(), BumpOnchainReason::SlotTaken { .. }));
        drop(guard);

        let uid = UserSpliceId(1);
        let mut confirmed_ch = channel(vec![candidate(uid, negotiated(7))]);
        confirmed_ch
            .splice_details
            .as_mut()
            .unwrap()
            .confirmed_candidate = Some(tender_ldk_engine::ConfirmedSpliceCandidate {
            txid: Txid::from_byte_array([7; 32]),
            confirmations: 1,
            confirmations_required: 6,
            splice_locked_sent: false,
        });
        assert_eq!(
            classify_bump_channels(&[confirmed_ch], &[uid]),
            BumpChannel::NoPendingSplice
        );
    }

    #[test]
    fn bump_onchain_direct_records_before_broadcast_and_recovers_signed_unrecorded() {
        let memory = Arc::new(Memory::default());
        let seed_kv = interleaved(&memory, usize::MAX);
        seed_direct_confirming(&seed_kv, 0, 1, 7);
        let prepared = direct_prepared(9, 50_000, 1_400, FeeRate::from_sat_per_kwu(2_500));
        let node = FakeNode::over(Ldk::default());
        node.set(|fake| fake.direct_bump_answer = DirectBumpAnswer::Prepared(prepared));

        let fail_second_write = interleaved(&memory, 1);
        let err = bump(&fail_second_write, &node, ID, 10).unwrap_err();
        assert!(matches!(
            err.reason(),
            BumpOnchainReason::SignedUnrecorded(KvError::Io { .. })
        ));
        assert_eq!(err.kind(), ErrorKind::Internal);
        assert_eq!(node.fake().direct_broadcasts, []);
        assert_eq!(read(&seed_kv, ID).pending_direct_bump(), Some(1));

        let healthy_kv = interleaved(&memory, usize::MAX);
        let shown = block_on(healthy_kv.onchain_payment(ID, &oracle(&node)))
            .unwrap()
            .unwrap();
        assert!(matches!(
            shown.state,
            OnchainSendState::Signed(SignedSend {
                state: SignedState::Confirming,
                version,
            }) if version.txid == prepared.txid
        ));
        assert_eq!(node.fake().direct_broadcasts, []);

        let mut events = healthy_kv.onchain_sends.attach_events();
        let held = block_on(healthy_kv.lock_onchain_send(ID, patience())).unwrap();
        let (settled_send, settled_view) = block_on(healthy_kv.settled_onchain_send(
            &ActivityStore::new(healthy_kv.clone()),
            &held,
            &node,
        ))
        .unwrap()
        .unwrap();
        drop(held);
        let settled = settled_send.payment(ID, &settled_view);
        assert!(matches!(
            settled.state,
            OnchainSendState::Signed(SignedSend {
                state: SignedState::Confirming,
                version,
            }) if version.txid == prepared.txid
        ));
        assert_eq!(node.fake().direct_broadcasts, vec![op_id(ID, 1)]);
        assert_eq!(read(&healthy_kv, ID).pending_direct_bump(), None);
        assert_eq!(read(&healthy_kv, ID).latest_direct_bump_for_test(), Some(1));
        assert_eq!(
            events.try_recv(),
            Ok(OnchainSendEvent::Confirming {
                id: ID,
                txid: prepared.txid,
            })
        );
    }

    #[test]
    fn bump_onchain_reports_unrecorded_unsettled_and_defers_splice_materialization() {
        let memory = Arc::new(Memory::default());
        let seed_kv = interleaved(&memory, usize::MAX);
        seed_direct_confirming(&seed_kv, 0, 1, 7);
        let node = FakeNode::over(Ldk::default());
        let fail_first_write = interleaved(&memory, 0);
        let err = bump(&fail_first_write, &node, ID, 10).unwrap_err();
        assert!(matches!(
            err.reason(),
            BumpOnchainReason::Unrecorded(KvError::Io { .. })
        ));
        assert_eq!(err.kind(), ErrorKind::Internal);
        assert_eq!(node.fake().direct_bump_asked, []);
        assert_eq!(read(&seed_kv, ID).pending_direct_bump(), None);

        let memory = Arc::new(Memory::default());
        let seed_kv = interleaved(&memory, usize::MAX);
        seed_direct_confirming(&seed_kv, 0, 1, 7);
        let node = FakeNode::over(Ldk::default());
        node.set(|fake| fake.direct_bump_answer = DirectBumpAnswer::TooLow(3_000));
        let fail_second_write = interleaved(&memory, 1);
        let err = bump(&fail_second_write, &node, ID, 10).unwrap_err();
        assert!(matches!(
            err.reason(),
            BumpOnchainReason::Unsettled {
                source: SettleError::Kv(KvError::Io { .. }),
                why,
            } if matches!(why.as_ref(), BumpOnchainReason::FeeRateBelowMinimum { .. })
        ));
        assert_eq!(read(&seed_kv, ID).pending_direct_bump(), Some(1));

        let uid = UserSpliceId(1);
        let ready_ldk = || Ldk {
            channels: vec![channel(vec![candidate(uid, negotiated(7))])],
            rounds: vec![(uid, round(7, Signed))],
            ..Ldk::default()
        };

        let memory = Arc::new(Memory::default());
        let seed_kv = interleaved(&memory, usize::MAX);
        seed_splice_confirming(&seed_kv, uid, Recorded::Negotiating);
        let node = FakeNode::over(ready_ldk());
        let fail_first_write = interleaved(&memory, 0);
        let err = bump(&fail_first_write, &node, ID, 10).unwrap_err();
        assert!(matches!(
            err.reason(),
            BumpOnchainReason::Unrecorded(KvError::Io { .. })
        ));
        assert_eq!(node.fake().bump_asked, []);
        assert_eq!(read(&seed_kv, ID).recorded, Recorded::Negotiating);
        assert_eq!(read(&seed_kv, ID).bump_splices(), []);

        let memory = Arc::new(Memory::default());
        let seed_kv = interleaved(&memory, usize::MAX);
        seed_splice_confirming(&seed_kv, uid, Recorded::Negotiating);
        let node = FakeNode::over(ready_ldk());
        node.set(|fake| fake.bump_answer = SpliceBumpAnswer::FeeRateTooLow(3_000));
        let fail_second_write = interleaved(&memory, 1);
        let err = bump(&fail_second_write, &node, ID, 10).unwrap_err();
        assert!(matches!(
            err.reason(),
            BumpOnchainReason::Unsettled {
                source: SettleError::Kv(KvError::Io { .. }),
                why,
            } if matches!(why.as_ref(), BumpOnchainReason::FeeRateBelowMinimum { .. })
        ));
        assert_eq!(read(&seed_kv, ID).bump_splices().len(), 1);

        let (_, kv) = store();
        seed_splice_confirming(&kv, uid, Recorded::Negotiating);
        let mut offline_ch = channel(vec![candidate(uid, negotiated(7))]);
        offline_ch.is_usable = false;
        let offline = FakeNode::over(Ldk {
            channels: vec![offline_ch],
            rounds: vec![(uid, round(7, Signed))],
            ..Ldk::default()
        });
        assert!(matches!(
            bump(&kv, &offline, ID, 10).unwrap_err().reason(),
            BumpOnchainReason::Offline
        ));
        assert_eq!(read(&kv, ID).recorded, Recorded::Negotiating);

        let no_cand = FakeNode::over(Ldk {
            channels: vec![usable_channel()],
            rounds: vec![(uid, round(7, Signed))],
            ..Ldk::default()
        });
        assert!(matches!(
            bump(&kv, &no_cand, ID, 10).unwrap_err().reason(),
            BumpOnchainReason::NotBumpable { .. }
        ));
        assert_eq!(read(&kv, ID).recorded, Recorded::Negotiating);

        assert!(matches!(
            bump(&kv, &FakeNode::over(ready_ldk()), ID, u64::MAX)
                .unwrap_err()
                .reason(),
            BumpOnchainReason::InsufficientFunds { .. }
        ));
        assert_eq!(read(&kv, ID).recorded, Recorded::Negotiating);
    }

    const OTHER_ID: OnchainSendId = OnchainSendId([0xcd; 32]);

    fn fail_stopped() -> FailStop {
        FailStop {
            operation: tender_ldk_engine::FailStopOperation::InputOwnersWrite,
            record: tender_ldk_engine::FailStopRecord::InputOwners,
            cause: tender_ldk_engine::FailStopCause::Cancelled,
        }
    }

    fn preflight_of(
        kv: &KvStore,
        node: &FakeNode,
        request: Request,
        duplicate: DuplicateSend,
    ) -> Result<OnchainPreflight, OnchainSendReason> {
        block_on(preflight(
            kv.clone(),
            node.clone(),
            MaxOnchainSendFeeRate::default(),
            request,
            duplicate,
        ))
    }

    /// As [`preflight_of`] refusing duplicates, asserting that the store is left as it was.
    fn quoted(
        memory: &Memory,
        kv: &KvStore,
        node: &FakeNode,
        request: Request,
    ) -> Result<OnchainPreflight, OnchainSendReason> {
        let before = memory.mutations();
        let quoted = preflight_of(kv, node, request, DuplicateSend::Refuse);
        assert_eq!(memory.mutations(), before);
        quoted
    }

    fn all() -> Request {
        Request {
            amount: Amount::All,
            ..request()
        }
    }

    fn coins() -> Vec<Unspent> {
        vec![
            coin(80_000, true, false),
            coin(10_000, false, false),
            coin(5_000, true, true),
        ]
    }

    const LEFT_OUT: LeftOut = LeftOut {
        locked: Sat(5_000),
        unconfirmed: Sat(10_000),
    };

    #[test]
    fn a_preflight_of_a_splice_out_quotes_amount_and_fee_without_writing() {
        let (memory, kv) = store();
        let node = FakeNode::usable();
        node.set(|fake| fake.max = Ok(60_000));
        for (request, amount) in [(request(), Sat(50_000)), (all(), Sat(60_000))] {
            assert_eq!(
                quoted(&memory, &kv, &node, request).unwrap(),
                OnchainPreflight {
                    amount,
                    estimate: ESTIMATE,
                    fee: Sat(321),
                    over_limit: false,
                    rate: ResolvedRate::Estimate(ESTIMATE),
                    source: OnchainSendSource::SpliceOut,
                }
            );
        }
        assert_eq!(node.asked(), vec![]);
        assert_eq!(memory.mutations(), 0);

        let high = quoted(
            &memory,
            &kv,
            &node,
            Request {
                fee: FeeSelection::Custom(NamedRate {
                    rate: SatPerKvb::new(20_000).unwrap(),
                    below_estimate: false,
                }),
                ..request()
            },
        )
        .unwrap();
        assert!(high.over_limit);
        assert!(!high.below_estimate());

        let low = quoted(
            &memory,
            &kv,
            &node,
            Request {
                fee: FeeSelection::Custom(NamedRate {
                    rate: SatPerKvb::new(1_000).unwrap(),
                    below_estimate: true,
                }),
                ..request()
            },
        )
        .unwrap();
        assert!(!low.over_limit);
        assert!(low.below_estimate());
    }

    #[test]
    fn a_preflight_of_a_direct_send_quotes_fee_and_coins_left_out_without_writing() {
        let (memory, kv) = store();
        let node = FakeNode::direct(coins(), 79_300);
        for (request, amount, fee) in [
            (request(), Sat(50_000), Sat(450)),
            (all(), Sat(79_300), Sat(700)),
        ] {
            assert_eq!(
                quoted(&memory, &kv, &node, request).unwrap(),
                OnchainPreflight {
                    amount,
                    estimate: ESTIMATE,
                    fee,
                    over_limit: false,
                    rate: ResolvedRate::Estimate(ESTIMATE),
                    source: OnchainSendSource::Direct { left_out: LEFT_OUT },
                }
            );
        }
        assert_eq!(node.fake().direct_fee_asked, vec![(Sat(50_000), ESTIMATE)]);
        assert_eq!(node.fake().direct_asked.len(), 0);
        assert_eq!(memory.mutations(), 0);
    }

    #[test]
    fn a_preflight_of_an_exact_direct_send_tells_why_its_fee_has_no_estimate() {
        let (memory, kv) = store();
        let node = FakeNode::direct(coins(), 79_300);
        node.set(|fake| fake.direct_fee = Err(NodeError::InsufficientFunds));
        let over = quoted(&memory, &kv, &node, request()).unwrap_err();
        assert!(
            matches!(
                over,
                OnchainSendReason::Refused(Refused::OverMaximum {
                    amount: Sat(50_000),
                    left_out: LEFT_OUT,
                    max: Sat(79_300),
                    ..
                })
            ),
            "{over:?}"
        );

        node.set(|fake| fake.direct_fee = Err(NodeError::OnchainTxCreationFailed));
        let cannot = quoted(&memory, &kv, &node, request()).unwrap_err();
        assert!(matches!(
            cannot,
            OnchainSendReason::CannotSendDirect {
                source: NodeError::OnchainTxCreationFailed,
                ..
            }
        ));

        let cause = fail_stopped();
        node.set(|fake| {
            fake.direct_fee = Err(NodeError::FailStopped);
            fake.stops_with = Some(cause.clone());
        });
        let stopped = quoted(&memory, &kv, &node, request()).unwrap_err();
        assert!(matches!(stopped, OnchainSendReason::FailStopped(stop) if *stop == cause));
    }

    /// Why a preflight over an empty store is refused, asserting that it wrote nothing.
    fn not_quoted(node: &FakeNode, request: Request) -> OnchainSendReason {
        let (memory, kv) = store();
        quoted(&memory, &kv, node, request).unwrap_err()
    }

    fn tiers_of(
        node: &FakeNode,
        amount: Amount,
    ) -> Result<OnchainTierPreflight, OnchainSendReason> {
        let (memory, kv) = store();
        let quoted = block_on(preflight_tiers(
            kv,
            node.clone(),
            MaxOnchainSendFeeRate::default(),
            request().address,
            amount,
            DuplicateSend::Refuse,
        ));
        assert_eq!(memory.mutations(), 0);
        assert_eq!(node.asked(), vec![]);
        quoted
    }

    #[test]
    fn a_tier_preflight_prices_each_priority_and_marks_the_ones_over_the_limit() {
        let node = FakeNode::usable();
        node.set(|fake| {
            fake.low = Some(FeeRate::from_sat_per_kwu(25));
            fake.high = Some(FeeRate::from_sat_per_kwu(3_751));
        });
        let tiers = tiers_of(&node, exactly(50_000)).unwrap();
        let tier = |priority, kwu, over_limit, below_estimate| OnchainTierQuote {
            below_estimate,
            priority,
            rate: FeeRate::from_sat_per_kwu(kwu).sat_per_kvb(),
            over_limit,
            outcome: TierQuoteOutcome::Available {
                amount: Sat(50_000),
                fee: Sat(321),
            },
        };
        assert_eq!(
            tiers,
            OnchainTierPreflight {
                all_tiers_equal: false,
                at_minimum: false,
                limit: MaxOnchainSendFeeRate::default(),
                source: OnchainSendSource::SpliceOut,
                tiers: [
                    tier(FeePriority::Low, 25, false, true),
                    tier(FeePriority::Medium, 500, false, false),
                    tier(FeePriority::High, 3_751, true, false),
                ],
            }
        );
        assert_eq!(
            node.fake().max_asked,
            [25, 500, 3_751].map(FeeRate::from_sat_per_kwu)
        );
    }

    #[test]
    fn a_tier_preflight_prices_tiers_at_one_rate_once() {
        let node = FakeNode::usable();
        let tiers = tiers_of(&node, exactly(50_000)).unwrap();
        assert!(tiers.all_tiers_equal);
        assert!(!tiers.at_minimum);
        assert_eq!(node.fake().max_asked, [ESTIMATE]);

        let quiet = FakeNode::usable();
        quiet.set(|fake| fake.estimate = FeeRate::from_sat_per_kwu(25));
        assert!(tiers_of(&quiet, exactly(50_000)).unwrap().at_minimum);
    }

    #[test]
    fn a_tier_preflight_says_which_priority_cannot_pay_and_what_coins_are_left_out() {
        let node = FakeNode::direct(coins(), 79_300);
        let tiers = tiers_of(&node, exactly(79_301)).unwrap();
        assert_eq!(
            tiers.source,
            OnchainSendSource::Direct { left_out: LEFT_OUT }
        );
        for tier in tiers.tiers {
            assert!(
                matches!(
                    tier.outcome,
                    TierQuoteOutcome::Refused(Refused::OverMaximum {
                        max: Sat(79_300),
                        ..
                    })
                ),
                "{tier:?}"
            );
        }
        node.set(|fake| fake.max_direct = Err(NodeError::OnchainTxCreationFailed));
        assert!(matches!(
            tiers_of(&node, Amount::All),
            Err(OnchainSendReason::CannotSendDirect { .. })
        ));
    }

    #[test]
    fn a_preflight_refuses_a_rate_or_an_amount_as_the_send_would() {
        let node = FakeNode::usable();
        let below = not_quoted(
            &node,
            Request {
                fee: FeeSelection::Custom(named(1)),
                ..request()
            },
        );
        assert!(matches!(
            below,
            OnchainSendReason::Rate(RateRefused::BelowEstimate { .. })
        ));

        let over = not_quoted(
            &node,
            Request {
                amount: exactly(50_001),
                ..request()
            },
        );
        assert!(matches!(
            over,
            OnchainSendReason::Refused(Refused::OverMaximum {
                max: Sat(50_000),
                ..
            })
        ));

        node.set(|fake| fake.max = Err(NodeError::InsufficientFunds));
        let nothing = not_quoted(&node, all());
        assert!(matches!(
            nothing,
            OnchainSendReason::Refused(Refused::NothingToSend { .. })
        ));

        node.set(|fake| fake.estimate = FeeRate::from_sat_per_kwu(100_000));
        let dear = not_quoted(&node, request());
        assert!(matches!(
            dear,
            OnchainSendReason::Rate(RateRefused::OverLimit { .. })
        ));
    }

    #[test]
    fn a_preflight_refuses_a_channel_or_a_close_as_the_send_would() {
        let listing = |channel| {
            FakeNode::over(Ldk {
                channels: vec![channel],
                ..Ldk::default()
            })
        };

        let splicing_channel = splicing(SpliceCandidateStatus::WaitingOnQuiescence);
        let unlocked = not_quoted(&listing(splicing_channel), request());
        assert!(matches!(
            unlocked,
            OnchainSendReason::Refused(Refused::SpliceUnlocked(_))
        ));

        let unusable = not_quoted(&listing(opening()), request());
        assert!(matches!(
            unusable,
            OnchainSendReason::Refused(Refused::ChannelUnusable)
        ));

        let away = not_quoted(&listing(offline()), request());
        assert!(matches!(away, OnchainSendReason::Offline));

        let closing = FakeNode::direct(coins(), 79_300);
        closing.set(|fake| fake.has_unresolved_close = true);
        let unresolved = not_quoted(&closing, request());
        assert!(matches!(
            unresolved,
            OnchainSendReason::Refused(Refused::CloseUnresolved)
        ));
    }

    #[test]
    fn a_preflight_of_a_fail_stopped_node_names_its_cause() {
        let (memory, kv) = store();
        let node = FakeNode::usable();
        let cause = fail_stopped();
        node.set(|fake| fake.fail_stop = Some(cause.clone()));
        let reason = quoted(&memory, &kv, &node, request()).unwrap_err();
        assert!(matches!(reason, OnchainSendReason::FailStopped(stop) if *stop == cause));
    }

    #[test]
    fn a_preflight_past_u32_sat_per_kwu_asks_ldk_for_nothing() {
        let (memory, kv) = store();
        for node in [FakeNode::usable(), FakeNode::direct(coins(), 79_300)] {
            let dear = Request {
                fee: FeeSelection::Custom(named(u64::from(u32::MAX))),
                ..request()
            };
            let reason = quoted(&memory, &kv, &node, dear).unwrap_err();
            assert!(matches!(
                reason,
                OnchainSendReason::Refused(Refused::OverMaximum { max: Sat(0), .. })
            ));
            assert_eq!(node.fake().max_asked.len(), 0);
        }
    }

    #[test]
    fn a_preflight_refuses_a_duplicate_of_a_send_in_flight_unless_allowed() {
        let (memory, kv) = store();
        let node = FakeNode::usable();
        block_on(make(&kv, &node, OTHER_ID, request())).unwrap();
        let before = memory.mutations();

        let reason = quoted(&memory, &kv, &node, request()).unwrap_err();
        assert!(
            matches!(&reason, OnchainSendReason::DuplicateInFlight { existing } if existing.id == OTHER_ID),
            "{reason:?}"
        );
        assert_eq!(reason.kind(), ErrorKind::State);

        let allowed = preflight_of(&kv, &node, request(), DuplicateSend::Allow).unwrap_err();
        assert!(matches!(
            allowed,
            OnchainSendReason::Refused(Refused::SpliceUnlocked(_))
        ));
        assert_eq!(memory.mutations(), before);

        let (memory, kv) = store();
        let node = FakeNode::direct(coins(), 79_300);
        block_on(make(&kv, &node, OTHER_ID, request())).unwrap();
        let reason = quoted(&memory, &kv, &node, request()).unwrap_err();
        assert!(matches!(
            reason,
            OnchainSendReason::DuplicateInFlight { .. }
        ));
        preflight_of(&kv, &node, request(), DuplicateSend::Allow).unwrap();
    }

    #[test]
    fn a_preflight_settles_an_interrupted_send_in_memory_only() {
        let (memory, kv) = store();
        let node = FakeNode::usable();
        block_on(begin_unasked(&kv, OTHER_ID, request(), ESTIMATE));

        quoted(&memory, &kv, &node, request()).unwrap();
        assert_eq!(read(&kv, OTHER_ID).recorded, Recorded::Negotiating);
        assert_eq!(kv.onchain_sends.open_ids(), vec![OTHER_ID]);

        block_on(make(&kv, &node, ID, request())).unwrap();
    }

    #[test]
    fn a_preflight_does_not_wait_for_a_send_in_use_and_counts_it_as_in_flight() {
        let (memory, kv) = store();
        let node = FakeNode::usable();
        block_on(begin_unasked(&kv, OTHER_ID, request(), ESTIMATE));
        let held = block_on(kv.onchain_sends.lock(OTHER_ID));
        let before = memory.mutations();

        let reason = quoted(&memory, &kv, &node, request()).unwrap_err();
        assert!(matches!(
            reason,
            OnchainSendReason::DuplicateInFlight { .. }
        ));
        let allowed = preflight_of(&kv, &node, request(), DuplicateSend::Allow).unwrap_err();
        assert!(matches!(
            allowed,
            OnchainSendReason::Refused(Refused::SpliceUnlocked(UnlockedSplice::Negotiating))
        ));
        assert_eq!(memory.mutations(), before);
        drop(held);
    }

    #[test]
    fn a_preflight_reads_a_signed_but_unrecorded_direct_send_as_the_send_does() {
        let memory = Arc::new(Memory::default());
        let node = FakeNode::direct(coins(), 79_300);
        let prepared = direct_prepared(12, 50_000, 700, ESTIMATE);
        node.set(|fake| fake.direct_answer = DirectAnswer::Prepares(prepared));
        let kv = interleaved(&memory, 1);
        let unrecorded = block_on(make(&kv, &node, OTHER_ID, request())).unwrap_err();
        assert!(matches!(
            unrecorded.reason(),
            OnchainSendReason::SignedUnrecorded(_)
        ));

        let reason = quoted(&memory, &kv, &node, request()).unwrap_err();
        assert!(matches!(
            reason,
            OnchainSendReason::DuplicateInFlight { existing }
                if matches!(
                    existing.state,
                    OnchainSendState::Signed(signed)
                        if signed.version.txid == prepared.txid
                            && signed.state == SignedState::Confirming
                )
        ));
        assert_eq!(read(&kv, OTHER_ID).recorded, Recorded::Negotiating);
        assert_eq!(node.fake().direct_broadcasts.len(), 0);
    }

    #[test]
    fn a_preflight_is_held_back_by_a_negotiating_splice_in() {
        let (memory, kv) = store();
        block_on(kv.write_splice_in(&crate::kv::SpliceInRecord {
            user_splice_id: UserSpliceId(55),
            rate: ESTIMATE,
            contribution: None,
            state: SpliceInRecordState::Negotiating,
        }))
        .unwrap();
        let reason = quoted(&memory, &kv, &FakeNode::usable(), request()).unwrap_err();
        assert!(matches!(
            reason,
            OnchainSendReason::Refused(Refused::SpliceUnlocked(UnlockedSplice::Negotiating))
        ));
    }

    #[test]
    fn a_preflight_passes_over_an_undecodable_record_and_reports_a_failed_read() {
        let (memory, kv) = store();
        let node = FakeNode::usable();
        block_on(begin_unasked(&kv, OTHER_ID, request(), ESTIMATE));
        KVStoreSync::write(
            &*memory,
            "tender",
            "onchain_payments",
            &OTHER_ID.to_string(),
            vec![0xff],
        )
        .unwrap();

        quoted(&memory, &kv, &node, request()).unwrap();
        assert_eq!(kv.onchain_sends.open_ids(), vec![OTHER_ID]);

        memory.fail_reads();
        let reason = quoted(&memory, &kv, &node, request()).unwrap_err();
        assert!(
            matches!(
                reason,
                OnchainSendReason::Unread(SettleError::Kv(KvError::Io { .. }))
            ),
            "{reason:?}"
        );
    }

    #[test]
    fn an_address_of_another_network_is_named() {
        let testnet: Address<NetworkUnchecked> = "tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx"
            .parse()
            .unwrap();
        let reason = on_network(testnet.clone(), Network::Regtest).unwrap_err();
        assert!(matches!(
            reason,
            OnchainSendReason::OtherNetwork {
                address,
                network: Network::Regtest,
                ..
            } if *address == testnet
        ));
    }

    #[test]
    fn failed_direct_bump_prepared_batch_leaves_onchain_payment_and_activity_unchanged() {
        let memory = Arc::new(Memory::default());
        let seed_kv = interleaved(&memory, usize::MAX);
        let seed_activity = ActivityStore::new(seed_kv.clone());
        seed_direct_confirming(&seed_kv, 0, 1, 7);
        let before_send = read(&seed_kv, ID);
        block_on(activity::record_onchain_send(
            &seed_activity,
            ID,
            &before_send,
            &SendView::default(),
            activity::OnchainSendWriteMode::Upsert,
            activity::OnchainSendFinalization::Defer,
            10,
        ))
        .unwrap();
        let activity_id = tender_core::activity::ActivityId::OnchainSend(ID);
        let before_entry = block_on(seed_activity.read_entry(activity_id))
            .unwrap()
            .unwrap();

        let prepared = direct_prepared(9, 50_000, 1_400, FeeRate::from_sat_per_kwu(2_500));
        let node = FakeNode::over(Ldk::default());
        node.set(|fake| fake.direct_bump_answer = DirectBumpAnswer::Prepared(prepared));

        // Fail the prepared-bump batch when it writes ACTIVITY_SECONDARY (the second write in bump_direct).
        let plan = crate::faults::parse(&format!("write tender/activity/os_{ID} 1 fail")).unwrap();
        let faulty_kv = KvStore::from_store(
            crate::faults::FaultyStore::new(
                tender_ldk_engine::lightning::util::persist::PaginatedKVStoreSyncWrapper(
                    Arc::clone(&memory),
                ),
                plan,
                None,
            )
            .unwrap(),
        );
        let err = bump(&faulty_kv, &node, ID, 10).unwrap_err();
        assert!(matches!(
            err.reason(),
            BumpOnchainReason::SignedUnrecorded(KvError::Io { .. })
        ));
        assert_eq!(node.fake().direct_broadcasts, []);
        // Neither onchain_payments/<id> (still pending_direct_bump = Some(1), no prepared txid)
        // nor activity/os_<id> advanced.
        let after_send = read(&seed_kv, ID);
        assert_eq!(after_send.pending_direct_bump(), Some(1));
        assert_eq!(after_send.latest_direct_bump_for_test(), None);
        assert_eq!(
            block_on(seed_activity.read_entry(activity_id)).unwrap(),
            Some(before_entry)
        );
    }
}
