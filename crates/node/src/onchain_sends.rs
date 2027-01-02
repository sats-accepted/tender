//! Spec 03, Records and restarts, and spec 04, Key layout and schema versioning: the
//! `tender / onchain_payments` records of sends on chain, how each is settled from what LDK and
//! LDK Node say of its splices and prepared direct sends, and what a read of one shows.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::future::{Future, ready};
use std::num::NonZeroU32;
use std::str::FromStr;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use tender_core::activity::UserSpliceId as BumpId;
use tender_core::amount::{Msat, Sat};
use tender_core::fee_rate::{
    FeePriority, FeeRate, MaxOnchainSendFeeRate, ResolvedRate, SatPerKvb, SatPerVb,
};
use tender_core::onchain_send::{
    self, Amount, Cost, FeeSelection, NamedRate, Observation, SignedSend, SignedState, Version,
};
use tender_ldk_engine::bitcoin::address::NetworkUnchecked;
use tender_ldk_engine::bitcoin::hashes::Hash as _;
use tender_ldk_engine::bitcoin::{Address, Txid};
use tender_ldk_engine::io::BatchOp;
use tender_ldk_engine::lightning::chain::channelmonitor::ANTI_REORG_DELAY;
use tender_ldk_engine::lightning::ln::channel_state::SpliceCandidateStatus;
use tender_ldk_engine::lightning::ln::channelmanager::PaymentId;
use tender_ldk_engine::lightning::util::persist::PageToken;
use tender_ldk_engine::lightning_types::payment::PaymentHash;
use tender_ldk_engine::payment::OnchainTxStatus;
use tender_ldk_engine::{
    ChannelDetails, Event, Node, NodeError, OnchainOperationId, PreparedBroadcastOutcome,
    PreparedOnchainTx, SpliceContribution, SpliceFailureReason, SpliceOutRound,
    SpliceOutRoundState, SpliceParameters, SpliceTxStatus, UserSpliceId, WalletTxDelta,
};
use tokio::runtime::Handle;
use tokio::sync::{OwnedMutexGuard, mpsc};
use tokio::task::JoinError;

use crate::activity::{self, OnchainSendFinalization, OnchainSendWriteMode};
use crate::activity_store::{
    ActivityStore, ActivityStoreError, CommitExtraOpsOnly, ModifyBatchError,
    PreCommitActivityFailure,
};
use crate::kv::{
    KvError, KvOperation, KvStore, NamedRateTooLow, ONCHAIN_PAYMENTS_SECONDARY, PRIMARY,
    RecordDecodeError, kv_io, parse_payment_hash_key, put_op, read_error,
};
use crate::pay::Attempt as SendAttempt;
use crate::slot::Starting;
use crate::splice_in::next_user_splice_id;
use crate::splice_out::{
    DirectSend, Negotiating, OnchainSendError, OnchainSendReason, Patience, Plan, SpliceOut,
    SpliceOutNode, blocking, decide, oracle, stopped,
};

pub use tender_core::onchain_send::OnchainSendId;

/// What the client asked for; a retry under the same id must ask for the same.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Request {
    pub(crate) address: Address,
    pub(crate) amount: Amount,
    pub(crate) fee: FeeSelection,
}

/// How an attempt at a send on chain is executed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AttemptKind {
    Direct { version: u32 },
    SpliceOut(UserSpliceId),
}

/// One try at a request, on record before LDK is asked for its splice or prepared transaction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Attempt {
    /// The estimate the attempt was made against, as [`FeeSelection::estimate`] picks it.
    pub(crate) estimate: FeeRate,
    pub(crate) kind: AttemptKind,
    /// `None` until LDK has built the transaction.
    pub(crate) built: Option<Built>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Built {
    /// What arrives at the address.
    pub(crate) amount: Sat,
    pub(crate) fee: Sat,
}

/// A signed transaction that pays the send, whoever started its round.
pub(crate) type SignedVersion = Version<Txid>;

/// The versions of a signed send, those of one funding oldest first: at least one, and none is ever
/// removed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Versions {
    first: SignedVersion,
    later: Vec<SignedVersion>,
}

impl Versions {
    pub(crate) fn one(first: SignedVersion) -> Self {
        Self {
            first,
            later: Vec::new(),
        }
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &SignedVersion> {
        std::iter::once(&self.first).chain(&self.later)
    }

    pub(crate) fn has_later(&self) -> bool {
        !self.later.is_empty()
    }

    pub(crate) fn len(&self) -> usize {
        1 + self.later.len()
    }

    /// With `version` before the first that `is_earlier` puts it before, else last; or with the cost
    /// its transaction lacked.
    fn with(mut self, version: SignedVersion, is_earlier: impl Fn(Txid, Txid) -> bool) -> Self {
        let known = std::iter::once(&mut self.first)
            .chain(&mut self.later)
            .find(|known| known.txid == version.txid);
        if let Some(known) = known {
            known.cost = known.cost.or(version.cost);
            return self;
        }
        let place = self
            .iter()
            .position(|later| is_earlier(version.txid, later.txid));
        match place {
            None => self.later.push(version),
            Some(0) => {
                let second = std::mem::replace(&mut self.first, version);
                self.later.insert(0, second);
            }
            Some(place) => self.later.insert(place - 1, version),
        }
        self
    }
}

/// Why a send failed before any version of it was signed.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum OnchainSendFailure {
    CannotInitiateRbf,
    ChannelClosing,
    ContributionInvalid,
    CounterpartyAborted,
    FeeRateTooLow,
    /// Nothing of the attempt can confirm, and the wallet did not learn from LDK why it ended.
    Interrupted,
    LocallyCanceled,
    NegotiationError,
    PeerDisconnected,
    /// LDK Node returned an error when asked for the splice.
    Refused,
    Unknown,
}

impl OnchainSendFailure {
    const EVERY: [Self; 11] = [
        Self::CannotInitiateRbf,
        Self::ChannelClosing,
        Self::ContributionInvalid,
        Self::CounterpartyAborted,
        Self::FeeRateTooLow,
        Self::Interrupted,
        Self::LocallyCanceled,
        Self::NegotiationError,
        Self::PeerDisconnected,
        Self::Refused,
        Self::Unknown,
    ];

    /// The reason's name, in `snake_case`; also its record form.
    pub const fn code(self) -> &'static str {
        match self {
            Self::CannotInitiateRbf => "cannot_initiate_rbf",
            Self::ChannelClosing => "channel_closing",
            Self::ContributionInvalid => "contribution_invalid",
            Self::CounterpartyAborted => "counterparty_aborted",
            Self::FeeRateTooLow => "fee_rate_too_low",
            Self::Interrupted => "interrupted",
            Self::LocallyCanceled => "locally_canceled",
            Self::NegotiationError => "negotiation_error",
            Self::PeerDisconnected => "peer_disconnected",
            Self::Refused => "refused",
            Self::Unknown => "unknown",
        }
    }
}

impl From<Option<&SpliceFailureReason>> for OnchainSendFailure {
    fn from(reason: Option<&SpliceFailureReason>) -> Self {
        match reason {
            None | Some(SpliceFailureReason::Unknown) => Self::Unknown,
            Some(SpliceFailureReason::CannotInitiateRbf) => Self::CannotInitiateRbf,
            Some(SpliceFailureReason::ChannelClosing) => Self::ChannelClosing,
            Some(SpliceFailureReason::ContributionInvalid) => Self::ContributionInvalid,
            Some(SpliceFailureReason::CounterpartyAborted { .. }) => Self::CounterpartyAborted,
            Some(SpliceFailureReason::FeeRateTooLow) => Self::FeeRateTooLow,
            Some(SpliceFailureReason::LocallyCanceled) => Self::LocallyCanceled,
            Some(SpliceFailureReason::NegotiationError { .. }) => Self::NegotiationError,
            Some(SpliceFailureReason::PeerDisconnected) => Self::PeerDisconnected,
        }
    }
}

/// Text that is not the name of an [`OnchainSendFailure`].
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[error("{0:?} is not a reason a send on chain fails for")]
pub struct NotOnchainSendFailure(pub String);

impl FromStr for OnchainSendFailure {
    type Err = NotOnchainSendFailure;

    fn from_str(code: &str) -> Result<Self, NotOnchainSendFailure> {
        Self::EVERY
            .into_iter()
            .find(|failure| failure.code() == code)
            .ok_or_else(|| NotOnchainSendFailure(code.to_string()))
    }
}

/// Persistent state of a signed send, including fee-bump metadata that cannot exist on
/// `Negotiating` or `Failed` records.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SignedRecord {
    pub(crate) versions: Versions,
    /// Fresh splice IDs allocated for fee bumps of this signed send (distinct from `replaced`).
    pub(crate) bump_splices: Vec<UserSpliceId>,
    /// In-flight direct RBF bump operation version, persisted before `prepare_bump_fee_rbf`.
    pub(crate) pending_direct_bump: Option<u32>,
    /// Highest direct RBF bump operation version recorded in `versions`.
    pub(crate) latest_direct_bump: Option<u32>,
}

impl SignedRecord {
    pub(crate) fn one(first: SignedVersion) -> Self {
        Self {
            versions: Versions::one(first),
            bump_splices: Vec::new(),
            pending_direct_bump: None,
            latest_direct_bump: None,
        }
    }
}

/// What the store knows of a send. Whether a signed one is confirming, confirmed or conflicted is
/// never stored, as a reorg can change it: `tender_core::onchain_send::state` derives it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Recorded {
    /// No round could confirm when this was written.
    Failed(OnchainSendFailure),
    Negotiating,
    Signed(SignedRecord),
}

/// A `tender / onchain_payments / <id_hex>` record.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct OnchainSend {
    pub(crate) request: Request,
    pub(crate) attempt: Attempt,
    /// Next unused direct-send operation version for this send's `id`.
    pub(crate) next_direct_version: u32,
    /// Splice-out attempts a retry replaced, oldest first; LDK can still sign one a crash brought back.
    pub(crate) replaced: Vec<UserSpliceId>,
    pub(crate) recorded: Recorded,
}

/// What a retry inherits from the failed send it replaces.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct Prior {
    next_direct_version: u32,
    replaced: Vec<UserSpliceId>,
}

/// A request under an id of which nothing can be paid, checked under the locks this holds: the
/// splice slot, taken first, and the send's. This and what it becomes keep the store and the node of
/// the check to themselves, so that no step can go by others or by another decision.
pub(crate) struct Cleared<N> {
    activity: ActivityStore,
    held: SendLock,
    kv: KvStore,
    next_direct_version: u32,
    node: N,
    /// The splice-out attempts that another one replaces.
    replaced: Vec<UserSpliceId>,
    request: Request,
    starting: Starting,
}

/// A cleared request, with how it is sent. Only [`Cleared::decide`] makes one.
pub(crate) struct Decided<N> {
    cleared: Cleared<N>,
    estimate: FeeRate,
    plan: Plan,
}

/// An attempt on record that LDK has yet to be asked for, under the locks of the check before it.
/// Dropping it records nothing, so an attempt whose outcome is unknown stays negotiating.
#[must_use = "LDK is to be asked for this attempt's send"]
pub(crate) struct BegunSend<N> {
    activity: ActivityStore,
    held: SendLock,
    kv: KvStore,
    node: N,
    plan: Plan,
    send: OnchainSend,
    starting: Starting,
}

impl<N: SpliceOutNode> Cleared<N> {
    /// Decides how the request is sent, from the channel and coins as they are now.
    pub(crate) async fn decide(
        self,
        limit: MaxOnchainSendFeeRate,
        negotiating: Negotiating,
    ) -> Result<Decided<N>, OnchainSendError> {
        let id = self.held.id;
        let node = self.node.clone();
        blocking(&node, move |node| {
            match decide(node, &self.request, limit, &negotiating) {
                Err(reason) => Err(OnchainSendError::new(id, reason)),
                Ok((estimate, plan)) => Ok(Decided {
                    cleared: self,
                    estimate,
                    plan,
                }),
            }
        })
        .await
        .map_err(|source| OnchainSendError::new(id, OnchainSendReason::Decide(source)))?
    }
}

impl<N> Decided<N> {
    /// Records the attempt.
    pub(crate) async fn begin(self) -> Result<BegunSend<N>, OnchainSendError> {
        let Self {
            cleared:
                Cleared {
                    activity,
                    held,
                    kv,
                    next_direct_version,
                    node,
                    replaced,
                    request,
                    starting,
                },
            estimate,
            plan,
        } = self;
        let id = held.id;
        let (kind, next_direct_version) = match &plan {
            Plan::Direct(_) => {
                let version = next_direct_version;
                let next = version.checked_add(1).ok_or_else(|| {
                    OnchainSendError::new(id, OnchainSendReason::DirectVersionExhausted)
                })?;
                (AttemptKind::Direct { version }, next)
            }
            Plan::SpliceOut(_) => {
                // New for every attempt: LDK Node may repeat the events of an earlier one.
                let user_splice_id = next_user_splice_id().map_err(|source| {
                    OnchainSendError::new(id, OnchainSendReason::Entropy(source))
                })?;
                (AttemptKind::SpliceOut(user_splice_id), next_direct_version)
            }
        };
        let send = OnchainSend {
            request,
            attempt: Attempt {
                estimate,
                kind,
                built: None,
            },
            next_direct_version,
            replaced,
            recorded: Recorded::Negotiating,
        };
        // Before the write, which can return an error and still be kept.
        kv.onchain_sends.clear_seen(&held);
        kv.onchain_sends.set_open(&held, true);
        activity::record_onchain_send_with_ops(
            &activity,
            id,
            &send,
            &SendView::default(),
            OnchainSendWriteMode::Upsert,
            OnchainSendFinalization::Defer,
            activity::unix_now_secs(),
            vec![write_onchain_send_op(id, &send)],
            CommitExtraOpsOnly,
        )
        .await
        .map_err(|err| OnchainSendError::new(id, OnchainSendReason::Unrecorded(err)))?;
        Ok(BegunSend {
            activity,
            held,
            kv,
            node,
            plan,
            send,
            starting,
        })
    }
}

impl<N: SpliceOutNode> BegunSend<N> {
    /// Asks LDK for the splice or prepared direct send, which nothing else does, and records the
    /// answer. The send as it is then, or why it failed at once.
    pub(crate) async fn make(self) -> Result<(SendAttempt, OnchainPayment), OnchainSendError> {
        let Self {
            activity,
            held,
            kv,
            node,
            plan,
            send,
            starting: _starting,
        } = self;
        let attempt = if send.is_retry() {
            SendAttempt::Again
        } else {
            SendAttempt::First
        };
        match plan {
            Plan::Direct(direct) => {
                make_direct(activity, held, kv, node, send, direct, attempt).await
            }
            Plan::SpliceOut(splice_out) => {
                make_splice(activity, held, kv, node, send, splice_out, attempt).await
            }
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "holds the locked direct-send context across persist, activity record, and broadcast"
)]
async fn record_direct_prepared<N: SpliceOutNode>(
    activity: &ActivityStore,
    held: &SendLock,
    kv: &KvStore,
    node: &N,
    send: OnchainSend,
    op_id: OnchainOperationId,
    prepared: PreparedOnchainTx,
    attempt: SendAttempt,
) -> Result<(SendAttempt, OnchainPayment), OnchainSendError> {
    let id = held.id;
    let signed = send.with_prepared(prepared);
    activity::record_onchain_send_with_ops(
        activity,
        id,
        &signed,
        &SendView::default(),
        OnchainSendWriteMode::Upsert,
        OnchainSendFinalization::Defer,
        activity::unix_now_secs(),
        vec![write_onchain_send_op(id, &signed)],
        CommitExtraOpsOnly,
    )
    .await
    .map_err(|err| OnchainSendError::new(id, OnchainSendReason::SignedUnrecorded(err)))?;
    kv.onchain_sends.clear_settled(held, &signed);
    kv.onchain_sends.seed_seen(
        held,
        Some(SeenSigned {
            phase: SignedPhase::Confirming,
            txid: prepared.txid,
        }),
    );
    kv.onchain_sends.emit(OnchainSendEvent::Confirming {
        id,
        txid: prepared.txid,
    });
    if let Err(source) = blocking(node, move |node| {
        let _ = node.broadcast_prepared(id, op_id);
    })
    .await
    {
        log::warn!(
            "broadcasting prepared direct send {id} (version {}): task did not finish: {source}",
            op_id.version
        );
    }
    Ok((attempt, signed.payment(id, &SendView::default())))
}

async fn make_direct<N: SpliceOutNode>(
    activity: ActivityStore,
    held: SendLock,
    kv: KvStore,
    node: N,
    send: OnchainSend,
    direct: DirectSend,
    attempt: SendAttempt,
) -> Result<(SendAttempt, OnchainPayment), OnchainSendError> {
    let id = held.id;
    let Some(op_id) = send.pending_direct_op_id(id) else {
        unreachable!("Plan::Direct holds a direct attempt");
    };
    let DirectSend { amount, rate, .. } = direct;
    let answer = blocking(&node, move |node| {
        node.prepare_direct(op_id, &direct)
            .map_err(|source| (stopped(node, source), source))
    })
    .await;
    let (ended, why) = match answer {
        Err(source) => (None, OnchainSendReason::Lost(source)),
        Ok(Err((Some(stop), _))) => {
            log::warn!("direct send {id} (version {}): {stop}", op_id.version);
            return Err(OnchainSendError::new(
                id,
                OnchainSendReason::FailStopped(stop),
            ));
        }
        Ok(Err((None, NodeError::ChannelCloseUnresolved))) => (
            Some(EndedAttempt::Direct(OnchainSendFailure::Refused)),
            OnchainSendReason::Refused(onchain_send::Refused::CloseUnresolved),
        ),
        Ok(Err((None, source))) => (
            Some(EndedAttempt::Direct(OnchainSendFailure::Refused)),
            OnchainSendReason::DirectRefused {
                amount,
                rate,
                source,
            },
        ),
        Ok(Ok(prepared)) => {
            return record_direct_prepared(
                &activity, &held, &kv, &node, send, op_id, prepared, attempt,
            )
            .await;
        }
    };
    log::warn!("direct send {id} (version {}): {why}", op_id.version);
    match kv
        .settle_held_send(
            &activity,
            &held,
            send,
            ended,
            Queued::SinceTheStart,
            Observe::OutsideLoop,
            &oracle(&node),
        )
        .await
    {
        Err(source) => Err(OnchainSendError::new(
            id,
            OnchainSendReason::Unsettled {
                why: Box::new(why),
                source,
            },
        )),
        Ok((send, view)) => {
            if view.direct.prepared == PreparedState::Corrupt {
                return Err(OnchainSendError::new(
                    id,
                    OnchainSendReason::Unsettled {
                        why: Box::new(why),
                        source: SettleError::CorruptPrepared {
                            id,
                            version: op_id.version,
                        },
                    },
                ));
            }
            let payment = send.payment(id, &view);
            match payment.state {
                OnchainSendState::Failed(_) => Err(OnchainSendError::new(id, why)),
                OnchainSendState::Negotiating if view.direct.fail_stopped => {
                    let stop = blocking(&node, SpliceOutNode::fail_stop)
                        .await
                        .ok()
                        .flatten();
                    Err(OnchainSendError::new(
                        id,
                        stop.map_or(why, |stop| OnchainSendReason::FailStopped(Box::new(stop))),
                    ))
                }
                // LDK has the transaction or a prior splice after all, so an error would invite a
                // second payment.
                OnchainSendState::Negotiating | OnchainSendState::Signed(_) => {
                    Ok((attempt, payment))
                }
            }
        }
    }
}

async fn make_splice<N: SpliceOutNode>(
    activity: ActivityStore,
    held: SendLock,
    kv: KvStore,
    node: N,
    send: OnchainSend,
    splice_out: SpliceOut,
    attempt: SendAttempt,
) -> Result<(SendAttempt, OnchainPayment), OnchainSendError> {
    let id = held.id;
    let AttemptKind::SpliceOut(user_splice_id) = send.attempt.kind else {
        unreachable!("Plan::SpliceOut holds a splice-out attempt");
    };
    let SpliceOut { amount, rate, .. } = splice_out;
    let answer = blocking(&node, move |node| {
        node.splice_out(&splice_out, user_splice_id)
            .map_err(|source| (stopped(node, source), source))
    })
    .await;
    let (ended, why) = match answer {
        Err(source) => (None, OnchainSendReason::Lost(source)),
        Ok(Err((stopped, source))) => {
            let refused = EndedAttempt::Splice(Ended {
                user_splice_id,
                why: OnchainSendFailure::Refused,
            });
            let why = match stopped {
                None => OnchainSendReason::SpliceRefused {
                    amount,
                    rate,
                    source,
                },
                Some(stop) => OnchainSendReason::FailStopped(stop),
            };
            (Some(refused), why)
        }
        Ok(Ok(contribution)) => {
            // Before writing `built`, so `BuiltUnrecorded` still counts the attempt accepted.
            kv.onchain_sends.accept(user_splice_id);
            let send = if let Some(updated) = built(&contribution)
                .and_then(|built| send.clone().with_built(user_splice_id, built))
            {
                activity::record_onchain_send_with_ops(
                    &activity,
                    id,
                    &updated,
                    &SendView::default(),
                    OnchainSendWriteMode::Upsert,
                    OnchainSendFinalization::Defer,
                    activity::unix_now_secs(),
                    vec![write_onchain_send_op(id, &updated)],
                    CommitExtraOpsOnly,
                )
                .await
                .map_err(|err| {
                    OnchainSendError::new(id, OnchainSendReason::BuiltUnrecorded(err))
                })?;
                updated
            } else {
                let _ = activity::record_onchain_send_with_ops(
                    &activity,
                    id,
                    &send,
                    &SendView::default(),
                    OnchainSendWriteMode::Upsert,
                    OnchainSendFinalization::Defer,
                    activity::unix_now_secs(),
                    Vec::new(),
                    CommitExtraOpsOnly,
                )
                .await;
                send
            };
            let payment = send.payment(id, &SendView::default());
            return Ok((attempt, payment));
        }
    };
    log::warn!("splice {user_splice_id} of send {id}: {why}");
    match kv
        .settle_held_send(
            &activity,
            &held,
            send,
            ended,
            Queued::SinceTheStart,
            Observe::OutsideLoop,
            &oracle(&node),
        )
        .await
    {
        Err(source) => Err(OnchainSendError::new(
            id,
            OnchainSendReason::Unsettled {
                why: Box::new(why),
                source,
            },
        )),
        Ok((send, view)) => {
            let payment = send.payment(id, &view);
            match payment.state {
                OnchainSendState::Failed(_) => Err(OnchainSendError::new(id, why)),
                // LDK has the splice after all, so an error would invite a second payment.
                OnchainSendState::Negotiating | OnchainSendState::Signed(_) => {
                    Ok((attempt, payment))
                }
            }
        }
    }
}

/// A signed round of a splice, as LDK lists it on a channel.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Round {
    user_splice_id: Option<UserSpliceId>,
    version: SignedVersion,
    built: Option<Built>,
}

/// What LDK and LDK Node say of the splices of one send, all its splice-out attempts together,
/// from [`splices_on_node`]; combined with [`DirectView`] in [`SendView`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Splices {
    /// No later than the block `rounds` were read at.
    best_height: u32,
    /// Waiting or negotiating splice candidates on listed channels under any of this send's ids.
    candidates: Vec<UserSpliceId>,
    /// Attempts of this send that have at least one round, all beaten `ANTI_REORG_DELAY` blocks
    /// deep and marked `Dead`.
    deep_rounds: Vec<UserSpliceId>,
    /// The signed rounds LDK lists on its channels, of any splice of the wallet's.
    listed: Vec<Round>,
    /// Attempts of this send that have at least one round whose state is not `Dead`.
    live_rounds: Vec<UserSpliceId>,
    /// The attempts LDK still has, or whose end it has yet to report.
    pending: Vec<UserSpliceId>,
    pub(crate) rounds: Vec<SpliceOutRound>,
    /// Attempts of this send that have at least one round in `SpliceOutRoundState::Signed`.
    signed_rounds: Vec<UserSpliceId>,
}

impl Splices {
    fn confirmed(&self) -> impl Iterator<Item = Txid> {
        self.rounds
            .iter()
            .filter(|round| matches!(round.status, SpliceTxStatus::Confirmed { .. }))
            .map(|round| round.txid)
    }

    /// The version of `txid`, with its cost if LDK lists it.
    fn version(&self, txid: Txid) -> SignedVersion {
        self.listed
            .iter()
            .map(|round| round.version)
            .find(|version| version.txid == txid)
            .unwrap_or(SignedVersion { txid, cost: None })
    }

    /// What LDK built for `user_splice_id` first: a later round bids another fee.
    fn built(&self, user_splice_id: UserSpliceId) -> Option<Built> {
        self.listed
            .iter()
            .find(|round| round.user_splice_id == Some(user_splice_id))
            .and_then(|round| round.built)
    }

    fn built_for_txid(&self, txid: Txid) -> Option<Built> {
        self.listed
            .iter()
            .find(|round| round.version.txid == txid)
            .and_then(|round| round.built)
    }

    /// Whether nothing of the send can be paid any more by LDK's current answer: no attempt is
    /// pending, no listed channel holds a waiting or negotiating candidate, and every round is dead.
    fn is_over(&self) -> bool {
        self.pending.is_empty()
            && self.candidates.is_empty()
            && self
                .rounds
                .iter()
                .all(|round| round.state == SpliceOutRoundState::Dead)
    }

    /// Whether a later status change of a splice-out can change this answer.
    fn is_open(&self) -> bool {
        !self.pending.is_empty()
            || !self.candidates.is_empty()
            || !self.rounds.iter().all(|round| self.is_final(round))
    }

    /// Whether `round` is beaten at least `ANTI_REORG_DELAY` blocks deep and marked dead.
    fn is_beaten_deep(&self, round: &SpliceOutRound) -> bool {
        is_round_beaten_deep(self.best_height, round)
    }

    /// Whether `round` has confirmed or been beaten so deep that LDK Node follows it no more. A round
    /// is not final before LDK Node calls it dead, whatever the depth, as its tip can lag.
    fn is_final(&self, round: &SpliceOutRound) -> bool {
        match round.status {
            SpliceTxStatus::Confirmed { confirmations, .. } => confirmations >= ANTI_REORG_DELAY,
            SpliceTxStatus::Conflicted { .. } => self.is_beaten_deep(round),
            SpliceTxStatus::Unconfirmed => false,
        }
    }

    /// Whether LDK Node lists `first` before `second` and the same transaction, or none yet, spends
    /// their fundings. For rounds of one funding that is the order they were negotiated in. Two
    /// unspent fundings are listed in the order LDK Node began to follow them, each with all its
    /// rounds.
    fn is_earlier(&self, first: Txid, second: Txid) -> bool {
        let place = |txid| {
            let at = self.rounds.iter().position(|round| round.txid == txid)?;
            Some((at, spender(self.rounds.get(at)?)))
        };
        match (place(first), place(second)) {
            (Some((first, by)), Some((second, other))) => first < second && by == other,
            _ => false,
        }
    }
}

/// What LDK Node's `prepared_onchain_txs` store holds for a direct attempt.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum PreparedState {
    #[default]
    Absent,
    /// Record exists on disk but failed to decode (`NodeError::CorruptPreparedOnchainTx`).
    Corrupt,
    Found(PreparedOnchainTx),
}

impl PreparedState {
    fn found(self) -> Option<PreparedOnchainTx> {
        match self {
            Self::Absent | Self::Corrupt => None,
            Self::Found(prepared) => Some(prepared),
        }
    }
}

/// What LDK Node's on-chain wallet says of a send's direct attempts and versions.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct DirectView {
    /// BDK wallet's best block height (`OnchainPayment::best_block_height`), read before `tx_statuses`.
    pub(crate) best_height: u32,
    pub(crate) fail_stopped: bool,
    /// Queried while `attempt.built` is `None` or a direct bump is pending (`pending_direct_bump`).
    pub(crate) prepared: PreparedState,
    /// BDK `tx_status` for direct versions (stored or prepared) not present in `splices.rounds`.
    pub(crate) tx_statuses: HashMap<Txid, OnchainTxStatus>,
}

impl DirectView {
    fn status_confirmed_deep(&self, txid: Txid) -> bool {
        matches!(
            self.tx_statuses.get(&txid),
            Some(OnchainTxStatus::Confirmed { confirmations, .. })
                if *confirmations >= ANTI_REORG_DELAY
        )
    }

    fn status_conflicted_deep(&self, txid: Txid) -> bool {
        matches!(
            self.tx_statuses.get(&txid),
            Some(OnchainTxStatus::Conflicted { height, .. })
                if (self.best_height + 1).saturating_sub(*height) >= ANTI_REORG_DELAY
        )
    }
}

/// Combined splice-out and direct-send snapshot from LDK Node for one send.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct SendView {
    pub(crate) direct: DirectView,
    pub(crate) splices: Splices,
    pub(crate) tx_deltas: HashMap<Txid, WalletTxDelta>,
}

impl SendView {
    fn observation(&self, txid: Txid) -> Observation<Txid> {
        if let Some(round) = self.splices.rounds.iter().find(|round| round.txid == txid) {
            return observation(&round.status);
        }
        self.direct
            .tx_statuses
            .get(&txid)
            .map_or(Observation::Unconfirmed, direct_observation)
    }

    fn direct_txids<'a>(&'a self, send: &'a OnchainSend) -> impl Iterator<Item = Txid> + 'a {
        let has_direct = send.next_direct_version > 0;
        let stored = has_direct
            .then(|| match &send.recorded {
                Recorded::Failed(_) | Recorded::Negotiating => None,
                Recorded::Signed(signed) => Some(signed.versions.iter().map(|v| v.txid)),
            })
            .flatten()
            .into_iter()
            .flatten();
        let prepared = self.direct.prepared.found().map(|prepared| prepared.txid);
        stored
            .chain(prepared)
            .filter(|txid| !self.splices.rounds.iter().any(|round| round.txid == *txid))
    }

    fn direct_is_open(&self, send: &OnchainSend) -> bool {
        let mut has_any = false;
        let mut all_conflicted_deep = true;
        for txid in self.direct_txids(send) {
            has_any = true;
            if self.direct.status_confirmed_deep(txid) {
                return false;
            }
            if !self.direct.status_conflicted_deep(txid) {
                all_conflicted_deep = false;
            }
        }
        has_any && !all_conflicted_deep
    }

    /// Whether any signed splice round or direct version of `send` is still open.
    fn is_signed_open(&self, send: &OnchainSend) -> bool {
        if self.direct.prepared == PreparedState::Corrupt {
            return false;
        }
        self.splices.is_open() || self.direct_is_open(send)
    }

    /// Whether `send` must remain in the in-memory `open` set.
    pub(crate) fn is_open(&self, send: &OnchainSend) -> bool {
        if self.direct.prepared == PreparedState::Corrupt {
            return false;
        }
        matches!(send.recorded, Recorded::Negotiating) || self.is_signed_open(send)
    }
}

/// Inputs [`send_view_on_node`] reads from LDK Node for one send.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct SendQuery {
    pub(crate) direct_op: Option<OnchainOperationId>,
    pub(crate) stored_txids: Vec<Txid>,
    pub(crate) user_splice_ids: Vec<UserSpliceId>,
}

/// How a negotiating send may end during settlement.
///
/// The live two-case rule (`Live`) holds for negotiating attempts because every wallet-initiated
/// fee bump carries its own `UserSpliceId` in `Recorded::Signed.bump_splices`, never on a
/// `Negotiating` record.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Settle<'a> {
    /// Before `Node::start`, when every LDK answer comes from disk.
    AtStart,
    /// While the node runs. Every attempt LDK accepted (in `accepted`) ends only by its persisted
    /// `SpliceNegotiationFailed` (in `reported`) with no live round or listed waiting/negotiating
    /// candidate, or by every round beaten six blocks deep with nothing pending by the unfiltered
    /// query. An attempt whose hand-over to LDK was refused or unknown (not in `accepted`) may end
    /// when nothing is pending, no candidate is listed and every round is dead.
    Live {
        accepted: &'a [UserSpliceId],
        reported: &'a [Ended],
    },
}

/// The confirmed transaction that spends the funding `round` does; two rounds of one funding agree.
fn spender(round: &SpliceOutRound) -> Option<Txid> {
    match round.status {
        SpliceTxStatus::Confirmed { .. } => Some(round.txid),
        SpliceTxStatus::Conflicted { by, .. } => Some(by),
        SpliceTxStatus::Unconfirmed => None,
    }
}

/// When LDK Node queued an event.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Queued {
    /// LDK may since have gone back to a state it wrote before it reported this.
    BeforeTheStart,
    SinceTheStart,
}

/// The end of an attempt, as LDK or LDK Node reports it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Ended {
    user_splice_id: UserSpliceId,
    why: OnchainSendFailure,
}

/// The end of either a direct or splice-out attempt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum EndedAttempt {
    Direct(OnchainSendFailure),
    Splice(Ended),
}

/// The state of a send, as a read reports it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OnchainSendState {
    /// Nothing of it can confirm.
    Failed(OnchainSendFailure),
    Negotiating,
    Signed(SignedSend<Txid>),
}

/// A send on chain, every attempt at it one.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OnchainPayment {
    pub id: OnchainSendId,
    pub address: Address,
    /// What the request asked to send.
    pub amount: Amount,
    /// What arrives at the address once recorded or listed by LDK; `None` before then or if lost
    /// before signing.
    pub built_amount: Option<Sat>,
    /// The estimate the latest attempt was made against: its priority's, or for a named rate the
    /// medium one.
    pub estimate: FeeRate,
    /// What the latest attempt bid.
    pub rate: ResolvedRate,
    pub state: OnchainSendState,
    /// On ordinary reads, the latest splice fee bump recorded at the send; only a successful
    /// [`crate::Wallet::bump_onchain`] handover response establishes the active bump ID to follow.
    pub bump_id: Option<BumpId>,
}

impl OnchainPayment {
    /// What arrives at the address: the exact requested amount, or for [`Amount::All`] what LDK
    /// built once recorded or listed.
    pub const fn effective_amount(&self) -> Option<Sat> {
        match self.amount {
            Amount::All => self.built_amount,
            Amount::Exact(exact) => Some(exact.sat()),
        }
    }

    /// The effective fee rate to display: preserves the exact user-named rate when the signed
    /// version matches its `sat/kWu` rate, and uses the signed version's rate when a replacement
    /// bid a different one. Callers needing a bump fee floor read `signed.version.cost` directly.
    pub fn effective_fee_rate(&self) -> SatPerKvb {
        let base = self.rate.sat_per_kvb();
        match self.state {
            OnchainSendState::Failed(_) | OnchainSendState::Negotiating => base,
            OnchainSendState::Signed(signed) => match signed.version.cost {
                Some(cost) if cost.rate != self.rate.fee_rate() => cost.rate.sat_per_kvb(),
                Some(_) | None => base,
            },
        }
    }
}

pub(crate) fn public_bump_id(id: UserSpliceId) -> BumpId {
    BumpId(id.0)
}

fn observation(status: &SpliceTxStatus) -> Observation<Txid> {
    match status {
        SpliceTxStatus::Confirmed { confirmations, .. } => Observation::Confirmed {
            // LDK Node counts 0 until its tip reaches the confirming block (`splice_watch.rs`,
            // `confirmations`).
            confirmations: NonZeroU32::new(*confirmations).unwrap_or(NonZeroU32::MIN),
        },
        SpliceTxStatus::Conflicted { by, .. } => Observation::Conflicted { by: *by },
        SpliceTxStatus::Unconfirmed => Observation::Unconfirmed,
    }
}

fn direct_observation(status: &OnchainTxStatus) -> Observation<Txid> {
    match status {
        OnchainTxStatus::Confirmed { confirmations, .. } => Observation::Confirmed {
            confirmations: NonZeroU32::new(*confirmations).unwrap_or(NonZeroU32::MIN),
        },
        OnchainTxStatus::Conflicted { by, .. } => Observation::Conflicted { by: *by },
        OnchainTxStatus::Unconfirmed => Observation::Unconfirmed,
    }
}

fn prepared_version(prepared: PreparedOnchainTx) -> SignedVersion {
    SignedVersion {
        txid: prepared.txid,
        cost: Some(Cost {
            fee: Sat(prepared.fee_sats),
            rate: FeeRate::from_sat_per_kwu(prepared.feerate_sat_per_kwu),
        }),
    }
}

fn prepared_built(prepared: PreparedOnchainTx) -> Built {
    Built {
        amount: Sat(prepared.amount_sats),
        fee: Sat(prepared.fee_sats),
    }
}

fn splices_live_ended(splices: &Splices, accepted: &[UserSpliceId], reported: &[Ended]) -> bool {
    let is_reported =
        |id: &UserSpliceId| reported.iter().any(|report| report.user_splice_id == *id);
    let all_rounds_dead = splices
        .rounds
        .iter()
        .all(|round| round.state == SpliceOutRoundState::Dead);
    let attempt_ended = |splice: &UserSpliceId| {
        is_reported(splice)
            || (splices.deep_rounds.contains(splice) && !splices.pending.contains(splice))
    };
    all_rounds_dead
        && splices.candidates.is_empty()
        && splices.pending.iter().all(is_reported)
        && accepted.iter().all(attempt_ended)
}

impl OnchainSend {
    /// The rate the attempt bid (spec 03, Fee rate).
    fn rate(&self) -> ResolvedRate {
        match self.request.fee {
            FeeSelection::Custom(named) => ResolvedRate::Named(named.rate),
            FeeSelection::Priority(_) => ResolvedRate::Estimate(self.attempt.estimate),
        }
    }

    /// Whether this send is a retry of an earlier splice-out or direct attempt under the same id.
    pub(crate) fn is_retry(&self) -> bool {
        !self.replaced.is_empty()
            || match self.attempt.kind {
                AttemptKind::Direct { version } => version > 0,
                AttemptKind::SpliceOut(_) => self.next_direct_version > 0,
            }
    }

    fn current_user_splice_id(&self) -> Option<UserSpliceId> {
        match self.attempt.kind {
            AttemptKind::Direct { .. } => None,
            AttemptKind::SpliceOut(id) => Some(id),
        }
    }

    #[cfg(test)]
    pub(crate) fn current_user_splice_id_for_test(&self) -> Option<UserSpliceId> {
        self.current_user_splice_id()
    }

    pub(crate) fn bump_splices(&self) -> &[UserSpliceId] {
        match &self.recorded {
            Recorded::Failed(_) | Recorded::Negotiating => &[],
            Recorded::Signed(signed) => &signed.bump_splices,
        }
    }

    pub(crate) fn pending_direct_bump(&self) -> Option<u32> {
        match &self.recorded {
            Recorded::Failed(_) | Recorded::Negotiating => None,
            Recorded::Signed(signed) => signed.pending_direct_bump,
        }
    }

    fn latest_direct_bump(&self) -> Option<u32> {
        match &self.recorded {
            Recorded::Failed(_) | Recorded::Negotiating => None,
            Recorded::Signed(signed) => signed.latest_direct_bump,
        }
    }

    #[cfg(test)]
    pub(crate) fn latest_direct_bump_for_test(&self) -> Option<u32> {
        self.latest_direct_bump()
    }

    /// The in-flight direct operation id: an unbuilt initial direct attempt or a pending direct bump.
    pub(crate) fn pending_direct_op_id(&self, id: OnchainSendId) -> Option<OnchainOperationId> {
        match (&self.attempt.kind, &self.recorded) {
            (AttemptKind::Direct { version }, _) if self.attempt.built.is_none() => {
                Some(OnchainOperationId {
                    payment_id: PaymentId(id.0),
                    version: *version,
                })
            }
            (_, Recorded::Signed(signed)) => {
                signed
                    .pending_direct_bump
                    .map(|version| OnchainOperationId {
                        payment_id: PaymentId(id.0),
                        version,
                    })
            }
            _ => None,
        }
    }

    /// The latest built direct operation id to rebroadcast during startup repair.
    pub(crate) fn rebroadcast_direct_op_id(&self, id: OnchainSendId) -> Option<OnchainOperationId> {
        self.attempt.built?;
        let version = self.latest_direct_bump().or(match self.attempt.kind {
            AttemptKind::Direct { version } => Some(version),
            AttemptKind::SpliceOut(_) => None,
        })?;
        Some(OnchainOperationId {
            payment_id: PaymentId(id.0),
            version,
        })
    }

    pub(crate) fn query(&self, id: OnchainSendId) -> SendQuery {
        let stored_txids = if self.next_direct_version > 0 {
            match &self.recorded {
                Recorded::Failed(_) | Recorded::Negotiating => Vec::new(),
                Recorded::Signed(signed) => signed.versions.iter().map(|v| v.txid).collect(),
            }
        } else {
            Vec::new()
        };
        SendQuery {
            direct_op: self.pending_direct_op_id(id),
            stored_txids,
            user_splice_ids: self.user_splice_ids(),
        }
    }

    /// Whether `user_splice_id` is of any splice-out attempt or bump at the send.
    fn holds(&self, user_splice_id: UserSpliceId) -> bool {
        self.current_user_splice_id() == Some(user_splice_id)
            || self.replaced.contains(&user_splice_id)
            || self.bump_splices().contains(&user_splice_id)
    }

    /// What another attempt at `request` would inherit, or why it may not begin.
    fn into_prior(
        self,
        id: OnchainSendId,
        request: &Request,
        view: &SendView,
    ) -> Result<Prior, OnchainSendReason> {
        let existing = Box::new(self.payment(id, view));
        if self.request != *request {
            return Err(OnchainSendReason::OtherRequest { existing });
        }
        if !self.may_retry(view) {
            return Err(OnchainSendReason::Underway { existing });
        }
        Ok(Prior {
            next_direct_version: self.next_direct_version,
            replaced: self.user_splice_ids(),
        })
    }

    pub(crate) fn payment(&self, id: OnchainSendId, view: &SendView) -> OnchainPayment {
        let state = self.shown(view);
        let fallback = || {
            self.attempt
                .built
                .or_else(|| view.direct.prepared.found().map(prepared_built))
                .or_else(|| {
                    self.user_splice_ids()
                        .into_iter()
                        .rev()
                        .find_map(|splice| view.splices.built(splice))
                })
        };
        let built_amount = match state {
            OnchainSendState::Signed(signed) => view
                .splices
                .built_for_txid(signed.version.txid)
                .or_else(fallback),
            OnchainSendState::Failed(_) | OnchainSendState::Negotiating => fallback(),
        }
        .map(|built| built.amount);
        OnchainPayment {
            id,
            address: self.request.address.clone(),
            amount: self.request.amount,
            built_amount,
            estimate: self.attempt.estimate,
            rate: self.rate(),
            state,
            bump_id: self.bump_splices().last().copied().map(public_bump_id),
        }
    }

    /// With what LDK built for the splice-out attempt of `user_splice_id`, or `None` if nothing changes.
    fn with_built(mut self, user_splice_id: UserSpliceId, built: Built) -> Option<Self> {
        (self.current_user_splice_id() == Some(user_splice_id) && self.attempt.built.is_none())
            .then(|| {
                self.attempt.built = Some(built);
                self
            })
    }

    /// With LDK Node's prepared direct transaction recorded as a signed version and built amount.
    pub(crate) fn with_prepared(mut self, prepared: PreparedOnchainTx) -> Self {
        let version = prepared_version(prepared);
        self.recorded = Recorded::Signed(match self.recorded {
            Recorded::Failed(_) | Recorded::Negotiating => SignedRecord::one(version),
            Recorded::Signed(mut signed) => {
                signed.versions = signed.versions.with(version, |_, _| false);
                if let Some(pending) = signed.pending_direct_bump.take()
                    && signed.versions.has_later()
                {
                    signed.latest_direct_bump = Some(pending);
                }
                signed
            }
        });
        if matches!(self.attempt.kind, AttemptKind::Direct { .. }) {
            self.attempt.built = self
                .attempt
                .built
                .or_else(|| Some(prepared_built(prepared)));
        }
        self
    }

    /// With the round of `txid` signed for `user_splice_id`, and each confirmed round, as a version;
    /// `None` if nothing changes or it is of no attempt. A signature overrides a failure, and one of a replaced attempt counts too: its
    /// transaction may be broadcast, so another attempt could pay again.
    fn with_negotiated_round(
        self,
        id: OnchainSendId,
        user_splice_id: UserSpliceId,
        txid: Txid,
        view: &SendView,
    ) -> Option<Self> {
        let is_replaced = self.replaced.contains(&user_splice_id);
        let mut next = self
            .clone()
            .with_round(user_splice_id, txid, &view.splices)
            .inspect(|_| {
                if is_replaced {
                    log::error!(
                        "transaction {txid} of send {id} is signed for splice \
                         {user_splice_id}, which a retry has replaced: the send may pay twice"
                    );
                }
            })
            .unwrap_or_else(|| self.clone());
        if let PreparedState::Found(prepared) = view.direct.prepared {
            next = next.with_prepared(prepared);
        }
        (next != self).then_some(next)
    }

    fn with_round(
        self,
        user_splice_id: UserSpliceId,
        txid: Txid,
        splices: &Splices,
    ) -> Option<Self> {
        if !self.holds(user_splice_id) {
            return None;
        }
        let signed = self
            .clone()
            .with_signed(txid, splices)
            .with_confirmed(splices);
        (signed != self).then_some(signed)
    }

    fn with_signed(mut self, txid: Txid, splices: &Splices) -> Self {
        let version = splices.version(txid);
        self.recorded = Recorded::Signed(match self.recorded {
            Recorded::Failed(_) | Recorded::Negotiating => SignedRecord::one(version),
            Recorded::Signed(mut signed) => {
                signed.versions = signed
                    .versions
                    .with(version, |first, second| splices.is_earlier(first, second));
                signed
            }
        });
        let attempt = &mut self.attempt;
        attempt.built = attempt.built.or_else(|| match attempt.kind {
            AttemptKind::Direct { .. } => None,
            AttemptKind::SpliceOut(id) => splices.built(id),
        });
        self
    }

    /// Materializes every signed splice round in `splices` (and any confirmed round) into the
    /// record so bump metadata always lives inside `Recorded::Signed`.
    pub(crate) fn with_signed_rounds(self, splices: &Splices) -> Self {
        splices
            .rounds
            .iter()
            .filter(|round| round.state == SpliceOutRoundState::Signed)
            .fold(self, |send, round| send.with_signed(round.txid, splices))
            .with_confirmed(splices)
    }

    pub(crate) fn log_replaced_signed_rounds(
        &self,
        id: OnchainSendId,
        before: &Self,
        splices: &Splices,
    ) {
        if self == before {
            return;
        }
        let had_txid = |txid: Txid| match &before.recorded {
            Recorded::Signed(signed) => signed.versions.iter().any(|version| version.txid == txid),
            Recorded::Failed(_) | Recorded::Negotiating => false,
        };
        for &uid in &before.replaced {
            if !splices.signed_rounds.contains(&uid) {
                continue;
            }
            let mut logged = false;
            for round in splices
                .listed
                .iter()
                .filter(|round| round.user_splice_id == Some(uid))
            {
                let txid = round.version.txid;
                if !had_txid(txid) {
                    log::error!(
                        "transaction {txid} of send {id} is signed for splice \
                         {uid}, which a retry has replaced: the send may pay twice"
                    );
                    logged = true;
                }
            }
            if !logged {
                log::error!(
                    "send {id} materialized a signed round for splice {uid}, \
                     which a retry has replaced: the send may pay twice"
                );
            }
        }
    }

    /// Every change to the record made by an answer includes this, or a send could be closed (see
    /// [`SendView::is_open`]) with a payment missing from it.
    fn with_confirmed(self, splices: &Splices) -> Self {
        splices
            .confirmed()
            .fold(self, |send, txid| send.with_signed(txid, splices))
    }

    /// Every splice-out attempt and bump id, to be asked about together: a round of one can rule
    /// out another's.
    pub(crate) fn user_splice_ids(&self) -> Vec<UserSpliceId> {
        self.replaced
            .iter()
            .copied()
            .chain(self.current_user_splice_id())
            .chain(self.bump_splices().iter().copied())
            .collect()
    }

    /// With each confirmed splice round and any prepared direct transaction as a version, and
    /// failed if it was negotiating and `mode` proves nothing of it can be paid any more; `None`
    /// if nothing changes. `ended` is the report that led here, if one did. It alone fails nothing:
    /// LDK can report the end of a round that may still confirm.
    ///
    /// While running, each accepted splice attempt ends in one of two cases (spec 03, Records and
    /// restarts; holds only with no fee bump under the same `user_splice_id`), when no round of the
    /// send is `Signed` or `Undecided`, no listed channel holds a waiting or negotiating candidate
    /// under any of its ids, and every pending id has been reported failed:
    /// 1. its persisted `SpliceNegotiationFailed` arrived since the start;
    /// 2. it has at least one round, every round of that attempt is beaten `ANTI_REORG_DELAY`
    ///    blocks deep and dead, and it is not pending.
    fn settled(
        self,
        view: &SendView,
        ended: Option<EndedAttempt>,
        mode: Settle<'_>,
    ) -> Option<Self> {
        let mut settled = self.clone().with_confirmed(&view.splices);
        match view.direct.prepared {
            PreparedState::Found(prepared) => {
                settled = settled.with_prepared(prepared);
            }
            PreparedState::Corrupt => {
                return (settled != self).then_some(settled);
            }
            PreparedState::Absent => {
                if (matches!(mode, Settle::AtStart) || !view.direct.fail_stopped)
                    && let Recorded::Signed(signed) = &mut settled.recorded
                {
                    signed.pending_direct_bump = None;
                }
            }
        }
        if settled.recorded == Recorded::Negotiating {
            let failure = match self.attempt.kind {
                AttemptKind::Direct { .. } => {
                    let ended_direct = match ended {
                        Some(EndedAttempt::Direct(why)) => Some(why),
                        Some(EndedAttempt::Splice(_)) | None => None,
                    };
                    match mode {
                        Settle::AtStart => view
                            .splices
                            .is_over()
                            .then(|| ended_direct.unwrap_or(OnchainSendFailure::Interrupted)),
                        Settle::Live { accepted, reported } => (!view.direct.fail_stopped
                            && splices_live_ended(&view.splices, accepted, reported))
                        .then(|| ended_direct.unwrap_or(OnchainSendFailure::Interrupted)),
                    }
                }
                AttemptKind::SpliceOut(current_splice) => {
                    let ended_for_current = match ended {
                        Some(EndedAttempt::Splice(ended))
                            if ended.user_splice_id == current_splice =>
                        {
                            Some(ended.why)
                        }
                        Some(EndedAttempt::Direct(_) | EndedAttempt::Splice(_)) | None => None,
                    };
                    match mode {
                        Settle::AtStart => view
                            .splices
                            .is_over()
                            .then(|| ended_for_current.unwrap_or(OnchainSendFailure::Interrupted)),
                        Settle::Live { accepted, reported } => {
                            let reported_current = reported
                                .iter()
                                .rev()
                                .find(|report| report.user_splice_id == current_splice)
                                .map(|report| report.why);
                            splices_live_ended(&view.splices, accepted, reported).then(|| {
                                ended_for_current
                                    .or(reported_current)
                                    .unwrap_or(OnchainSendFailure::Interrupted)
                            })
                        }
                    }
                }
            };
            if let Some(why) = failure {
                settled.recorded = Recorded::Failed(why);
            }
        }
        (settled != self).then_some(settled)
    }

    /// Whether another attempt may begin. LDK can still sign an attempt it has pending, which cannot be
    /// told here from one whose end it has reported and yet to drop.
    fn may_retry(&self, view: &SendView) -> bool {
        matches!(self.recorded, Recorded::Failed(_))
            && view.splices.is_over()
            && view.direct.prepared == PreparedState::Absent
    }

    /// The derived phase and txid of this send's stored signed versions alone, without unstored rounds.
    fn stored_seen(&self, view: &SendView) -> Option<SeenSigned> {
        let Recorded::Signed(signed) = &self.recorded else {
            return None;
        };
        let versions: Vec<_> = signed
            .versions
            .iter()
            .copied()
            .map(|version| (version, view.observation(version.txid)))
            .collect();
        onchain_send::state(&versions).map(|signed| SeenSigned {
            phase: SignedPhase::from(signed.state),
            txid: signed.version.txid,
        })
    }

    /// The send's state.
    pub(crate) fn shown(&self, view: &SendView) -> OnchainSendState {
        let stored: Vec<SignedVersion> = match &self.recorded {
            Recorded::Failed(_) | Recorded::Negotiating => Vec::new(),
            Recorded::Signed(signed) => signed.versions.iter().copied().collect(),
        };
        let unstored_splices = view
            .splices
            .rounds
            .iter()
            .filter(|round| round.state == SpliceOutRoundState::Signed)
            .map(|round| view.splices.version(round.txid))
            .filter(|round| stored.iter().all(|version| version.txid != round.txid));
        let unstored_prepared = view
            .direct
            .prepared
            .found()
            .map(prepared_version)
            .filter(|prepared| stored.iter().all(|version| version.txid != prepared.txid));
        // Stored ones after unstored splices; prepared last so it shows if unrecorded.
        let versions: Vec<_> = unstored_splices
            .chain(stored.iter().copied())
            .chain(unstored_prepared)
            .map(|version| (version, view.observation(version.txid)))
            .collect();
        match (onchain_send::state(&versions), &self.recorded) {
            (Some(signed), _) => OnchainSendState::Signed(signed),
            (None, Recorded::Failed(why))
                if view.splices.is_over() && view.direct.prepared == PreparedState::Absent =>
            {
                OnchainSendState::Failed(*why)
            }
            (None, _) => OnchainSendState::Negotiating,
        }
    }
}

/// The flags of a record that say which form a field takes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OnchainSendTag {
    Amount,
    Attempt,
    BelowEstimate,
    Built,
    Cost,
    FeePriority,
    FeeRate,
    LatestDirectBump,
    PendingDirectBump,
    State,
}

impl fmt::Display for OnchainSendTag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Amount => "amount",
            Self::Attempt => "attempt",
            Self::BelowEstimate => "below-estimate",
            Self::Built => "built splice",
            Self::Cost => "version cost",
            Self::FeePriority => "fee priority",
            Self::FeeRate => "fee rate",
            Self::LatestDirectBump => "latest direct bump",
            Self::PendingDirectBump => "pending direct bump",
            Self::State => "state",
        })
    }
}

pub(crate) const ONCHAIN_SEND_RECORD_VERSION: u8 = 4;
const SPLICE_OUT: u8 = 1;
const DIRECT: u8 = 2;

const fn priority_tag(priority: FeePriority) -> u8 {
    match priority {
        FeePriority::High => 2,
        FeePriority::Low => 0,
        FeePriority::Medium => 1,
    }
}

fn encode_optional<const N: usize>(out: &mut Vec<u8>, fields: Option<[u64; N]>) {
    match fields {
        None => out.push(0),
        Some(fields) => {
            out.push(1);
            for field in fields {
                out.extend_from_slice(&field.to_be_bytes());
            }
        }
    }
}

fn encode_optional_u32(out: &mut Vec<u8>, value: Option<u32>) {
    match value {
        None => out.push(0),
        Some(value) => {
            out.push(1);
            out.extend_from_slice(&value.to_be_bytes());
        }
    }
}

#[cfg(test)]
pub(crate) fn encode_for_test(send: &OnchainSend) -> Vec<u8> {
    encode(send)
}

fn encode(send: &OnchainSend) -> Vec<u8> {
    let OnchainSend {
        request,
        attempt,
        next_direct_version,
        replaced,
        recorded,
    } = send;
    let mut out = vec![ONCHAIN_SEND_RECORD_VERSION];
    let address = request.address.to_string();
    out.extend_from_slice(&(address.len() as u64).to_be_bytes());
    out.extend_from_slice(address.as_bytes());
    encode_optional(
        &mut out,
        match request.amount {
            Amount::All => None,
            Amount::Exact(exact) => Some([Msat::from(exact.sat()).0]),
        },
    );
    match request.fee {
        FeeSelection::Custom(named) => {
            encode_optional(&mut out, Some([named.rate.get()]));
            out.push(u8::from(named.below_estimate));
        }
        FeeSelection::Priority(priority) => out.extend_from_slice(&[0, priority_tag(priority)]),
    }
    out.extend_from_slice(&attempt.estimate.sat_per_kwu().to_be_bytes());
    match attempt.kind {
        AttemptKind::Direct { version } => {
            out.push(DIRECT);
            out.extend_from_slice(&version.to_be_bytes());
        }
        AttemptKind::SpliceOut(user_splice_id) => {
            out.push(SPLICE_OUT);
            out.extend_from_slice(&user_splice_id.0.to_be_bytes());
        }
    }
    encode_optional(
        &mut out,
        attempt.built.map(|built| [built.amount.0, built.fee.0]),
    );
    out.extend_from_slice(&next_direct_version.to_be_bytes());
    out.extend_from_slice(&(replaced.len() as u64).to_be_bytes());
    for user_splice_id in replaced {
        out.extend_from_slice(&user_splice_id.0.to_be_bytes());
    }
    match recorded {
        Recorded::Failed(failure) => {
            out.push(1);
            out.extend_from_slice(failure.code().as_bytes());
        }
        Recorded::Negotiating => out.push(0),
        Recorded::Signed(signed) => {
            out.push(2);
            out.extend_from_slice(&(signed.versions.iter().count() as u64).to_be_bytes());
            for SignedVersion { txid, cost } in signed.versions.iter() {
                out.extend_from_slice(&txid.to_byte_array());
                encode_optional(
                    &mut out,
                    cost.map(|cost| [cost.fee.0, cost.rate.sat_per_kwu()]),
                );
            }
            out.extend_from_slice(&(signed.bump_splices.len() as u64).to_be_bytes());
            for user_splice_id in &signed.bump_splices {
                out.extend_from_slice(&user_splice_id.0.to_be_bytes());
            }
            encode_optional_u32(&mut out, signed.pending_direct_bump);
            encode_optional_u32(&mut out, signed.latest_direct_bump);
        }
    }
    out
}

/// What is left to read of a record of `len` bytes.
struct Reader<'a> {
    rest: &'a [u8],
    len: usize,
}

impl<'a> Reader<'a> {
    fn bytes(&mut self, count: usize) -> Result<&'a [u8], RecordDecodeError> {
        let (bytes, rest) =
            self.rest
                .split_at_checked(count)
                .ok_or(RecordDecodeError::Truncated {
                    len: self.len,
                    min_len: (self.len - self.rest.len()).saturating_add(count),
                })?;
        self.rest = rest;
        Ok(bytes)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], RecordDecodeError> {
        let mut array = [0; N];
        array.copy_from_slice(self.bytes(N)?);
        Ok(array)
    }

    fn u32(&mut self) -> Result<u32, RecordDecodeError> {
        self.array().map(u32::from_be_bytes)
    }

    fn u64(&mut self) -> Result<u64, RecordDecodeError> {
        self.array().map(u64::from_be_bytes)
    }

    fn flag(&mut self, field: OnchainSendTag) -> Result<bool, RecordDecodeError> {
        match self.array()? {
            [0] => Ok(false),
            [1] => Ok(true),
            [tag] => Err(RecordDecodeError::InvalidOnchainSendTag { field, tag }),
        }
    }

    fn optional<const N: usize>(
        &mut self,
        field: OnchainSendTag,
    ) -> Result<Option<[u64; N]>, RecordDecodeError> {
        if !self.flag(field)? {
            return Ok(None);
        }
        let mut fields = [0; N];
        for slot in &mut fields {
            *slot = self.u64()?;
        }
        Ok(Some(fields))
    }

    fn optional_u32(&mut self, field: OnchainSendTag) -> Result<Option<u32>, RecordDecodeError> {
        if !self.flag(field)? {
            return Ok(None);
        }
        self.u32().map(Some)
    }

    fn text(&mut self, count: usize) -> Result<&'a str, RecordDecodeError> {
        std::str::from_utf8(self.bytes(count)?).map_err(|_| RecordDecodeError::NotUtf8)
    }

    fn user_splice_id(&mut self) -> Result<UserSpliceId, RecordDecodeError> {
        self.array().map(u128::from_be_bytes).map(UserSpliceId)
    }

    fn version(&mut self) -> Result<SignedVersion, RecordDecodeError> {
        Ok(SignedVersion {
            txid: Txid::from_byte_array(self.array()?),
            cost: self
                .optional(OnchainSendTag::Cost)?
                .map(|[fee, rate]| {
                    Ok(Cost {
                        fee: Sat(fee),
                        rate: fee_rate(rate)?,
                    })
                })
                .transpose()?,
        })
    }
}

fn fee_rate(sat_per_kwu: u64) -> Result<FeeRate, RecordDecodeError> {
    if sat_per_kwu < FeeRate::MIN_ONCHAIN_SAT_PER_KWU {
        return Err(RecordDecodeError::FeeRateBelowOnchainFloor { sat_per_kwu });
    }
    Ok(FeeRate::from_sat_per_kwu(sat_per_kwu))
}

/// The rate a request names, in sat/kvB from version 4 and whole sat/vB before.
fn decode_named_rate(rate: u64, version: u8) -> Result<SatPerKvb, NamedRateTooLow> {
    if version >= 4 {
        SatPerKvb::new(rate).map_err(NamedRateTooLow::SatPerKvb)
    } else {
        SatPerVb::new(rate)
            .map(SatPerKvb::from_sat_per_vb)
            .map_err(NamedRateTooLow::SatPerVb)
    }
}

/// Versions 1 to 3 hold no priority: a request that named no rate bid what is now the medium one.
fn decode_fee(reader: &mut Reader<'_>, version: u8) -> Result<FeeSelection, RecordDecodeError> {
    let named = reader.optional(OnchainSendTag::FeeRate)?;
    if let Some([rate]) = named {
        return Ok(FeeSelection::Custom(NamedRate {
            rate: decode_named_rate(rate, version).map_err(RecordDecodeError::InvalidFeeRate)?,
            below_estimate: reader.flag(OnchainSendTag::BelowEstimate)?,
        }));
    }
    if version < 4 {
        return Ok(FeeSelection::default());
    }
    let priority = match reader.array()? {
        [0] => FeePriority::Low,
        [1] => FeePriority::Medium,
        [2] => FeePriority::High,
        [tag] => {
            return Err(RecordDecodeError::InvalidOnchainSendTag {
                field: OnchainSendTag::FeePriority,
                tag,
            });
        }
    };
    Ok(FeeSelection::Priority(priority))
}

fn decode_request(reader: &mut Reader<'_>, version: u8) -> Result<Request, RecordDecodeError> {
    // A length past `usize` is past the record's end too.
    let address_len = usize::try_from(reader.u64()?).unwrap_or(usize::MAX);
    let address = reader
        .text(address_len)?
        .parse::<Address<NetworkUnchecked>>()
        .map_err(|source| RecordDecodeError::InvalidAddress(Box::new(source)))?
        // Checked before it was recorded, and `schema_version` binds the store to one network.
        .assume_checked();
    let amount =
        reader
            .optional(OnchainSendTag::Amount)?
            .map_or(Ok(Amount::All), |[msat]: [u64; 1]| {
                Msat(msat)
                    .try_into()
                    .map(Amount::Exact)
                    .map_err(RecordDecodeError::InvalidAmount)
            })?;
    Ok(Request {
        address,
        amount,
        fee: decode_fee(reader, version)?,
    })
}

fn decode_attempt(reader: &mut Reader<'_>, version: u8) -> Result<Attempt, RecordDecodeError> {
    let estimate = fee_rate(reader.u64()?)?;
    let kind = match (version, reader.array()?) {
        (_, [SPLICE_OUT]) => AttemptKind::SpliceOut(reader.user_splice_id()?),
        (2.., [DIRECT]) => AttemptKind::Direct {
            version: reader.u32()?,
        },
        (_, [tag]) => {
            return Err(RecordDecodeError::InvalidOnchainSendTag {
                field: OnchainSendTag::Attempt,
                tag,
            });
        }
    };
    Ok(Attempt {
        estimate,
        kind,
        built: reader
            .optional(OnchainSendTag::Built)?
            .map(|[amount, fee]| Built {
                amount: Sat(amount),
                fee: Sat(fee),
            }),
    })
}

fn decode_replaced(reader: &mut Reader<'_>) -> Result<Vec<UserSpliceId>, RecordDecodeError> {
    let count = reader.u64()?;
    (0..count).map(|_| reader.user_splice_id()).collect()
}

fn decode_recorded(reader: &mut Reader<'_>, version: u8) -> Result<Recorded, RecordDecodeError> {
    match reader.array()? {
        [0] => Ok(Recorded::Negotiating),
        [1] => reader
            .text(reader.rest.len())?
            .parse()
            .map(Recorded::Failed)
            .map_err(RecordDecodeError::UnknownOnchainSendFailure),
        [2] => {
            let later = reader
                .u64()?
                .checked_sub(1)
                .ok_or(RecordDecodeError::NoSignedVersion)?;
            let versions = Versions {
                first: reader.version()?,
                later: (0..later)
                    .map(|_| reader.version())
                    .collect::<Result<_, _>>()?,
            };
            let (bump_splices, pending_direct_bump, latest_direct_bump) = if version >= 3 {
                let count = reader.u64()?;
                let bump_splices = (0..count)
                    .map(|_| reader.user_splice_id())
                    .collect::<Result<_, _>>()?;
                let pending_direct_bump = reader.optional_u32(OnchainSendTag::PendingDirectBump)?;
                let latest_direct_bump = reader.optional_u32(OnchainSendTag::LatestDirectBump)?;
                (bump_splices, pending_direct_bump, latest_direct_bump)
            } else {
                (Vec::new(), None, None)
            };
            Ok(Recorded::Signed(SignedRecord {
                versions,
                bump_splices,
                pending_direct_bump,
                latest_direct_bump,
            }))
        }
        [tag] => Err(RecordDecodeError::InvalidOnchainSendTag {
            field: OnchainSendTag::State,
            tag,
        }),
    }
}

fn decode(bytes: &[u8]) -> Result<OnchainSend, RecordDecodeError> {
    let (&found, rest) = bytes.split_first().ok_or(RecordDecodeError::Empty)?;
    if found == 0 || found > ONCHAIN_SEND_RECORD_VERSION {
        return Err(RecordDecodeError::UnsupportedVersion {
            found,
            known: ONCHAIN_SEND_RECORD_VERSION,
        });
    }
    let mut reader = Reader {
        rest,
        len: bytes.len(),
    };
    let request = decode_request(&mut reader, found)?;
    let attempt = decode_attempt(&mut reader, found)?;
    let next_direct_version = if found >= 2 { reader.u32()? } else { 0 };
    // An unbuilt attempt is the latest to take a version; bumps take later ones once it is built.
    if let AttemptKind::Direct { version } = attempt.kind
        && match attempt.built {
            None => version.checked_add(1) != Some(next_direct_version),
            Some(_) => next_direct_version <= version,
        }
    {
        return Err(RecordDecodeError::InvalidDirectVersion {
            next: next_direct_version,
            version,
        });
    }
    let replaced = decode_replaced(&mut reader)?;
    let recorded = decode_recorded(&mut reader, found)?;
    if matches!(attempt.kind, AttemptKind::Direct { .. })
        && attempt.built.is_some()
        && !matches!(recorded, Recorded::Signed(_))
    {
        return Err(RecordDecodeError::DirectBuiltWithoutSigned);
    }
    if let Recorded::Signed(signed) = &recorded {
        if !signed.bump_splices.is_empty()
            && !matches!(attempt.kind, AttemptKind::SpliceOut(_))
            && replaced.is_empty()
        {
            return Err(RecordDecodeError::BumpSplicesWithoutSpliceAttempt);
        }
        if signed.pending_direct_bump.is_some() || signed.latest_direct_bump.is_some() {
            let AttemptKind::Direct { version: base } = attempt.kind else {
                return Err(RecordDecodeError::DirectBumpWithoutBuiltDirect);
            };
            if attempt.built.is_none() {
                return Err(RecordDecodeError::DirectBumpWithoutBuiltDirect);
            }
            if let Some(latest) = signed.latest_direct_bump
                && (!signed.versions.has_later() || latest <= base || latest >= next_direct_version)
            {
                return Err(RecordDecodeError::InvalidLatestDirectBump {
                    base,
                    latest,
                    next: next_direct_version,
                    version_count: signed.versions.len(),
                });
            }
            if let Some(pending) = signed.pending_direct_bump
                && (pending <= base
                    || pending.checked_add(1) != Some(next_direct_version)
                    || signed
                        .latest_direct_bump
                        .is_some_and(|latest| pending <= latest))
            {
                return Err(RecordDecodeError::InvalidPendingDirectBump {
                    base,
                    latest: signed.latest_direct_bump,
                    next: next_direct_version,
                    pending,
                });
            }
        }
    }
    let send = OnchainSend {
        request,
        attempt,
        next_direct_version,
        replaced,
        recorded,
    };
    if reader.rest.is_empty() {
        Ok(send)
    } else {
        Err(RecordDecodeError::TrailingBytes {
            count: reader.rest.len(),
        })
    }
}

/// A state change of a send on chain (spec 03, Events).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum OnchainSendEvent {
    BumpFailed {
        id: OnchainSendId,
        bump_id: BumpId,
        reason: OnchainSendFailure,
    },
    Confirmed {
        id: OnchainSendId,
        txid: Txid,
    },
    Confirming {
        id: OnchainSendId,
        txid: Txid,
    },
    Conflicted {
        id: OnchainSendId,
        txid: Txid,
    },
    Failed {
        id: OnchainSendId,
        reason: OnchainSendFailure,
    },
}

/// The derived phase of a signed send, compared in memory across evaluations (spec 03, Events).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SignedPhase {
    Confirmed,
    Confirming,
    Conflicted,
}

/// Last observed phase and reported txid of a signed send, so a replacement txid emits again.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct SeenSigned {
    pub(crate) phase: SignedPhase,
    pub(crate) txid: Txid,
}

impl From<SignedState> for SignedPhase {
    fn from(state: SignedState) -> Self {
        match state {
            SignedState::Confirmed { .. } => Self::Confirmed,
            SignedState::Confirming => Self::Confirming,
            SignedState::Conflicted => Self::Conflicted,
        }
    }
}

impl SignedPhase {
    pub(crate) fn event(self, id: OnchainSendId, txid: Txid) -> OnchainSendEvent {
        match self {
            Self::Confirmed => OnchainSendEvent::Confirmed { id, txid },
            Self::Confirming => OnchainSendEvent::Confirming { id, txid },
            Self::Conflicted => OnchainSendEvent::Conflicted { id, txid },
        }
    }
}

/// Whether [`Sends::observe_seen`] retains the new observation in `seen` after comparing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Seen {
    Drop,
    Keep,
}

/// How [`KvStore::change_asked_send`] updates the open set and raises events after a write.
pub(crate) enum Observe<'a> {
    /// Live event loop: updates `open` and `seen`, collecting any state-change event.
    Collect(&'a mut Vec<OnchainSendEvent>),
    /// Background or request path outside the event loop: emits `Failed` and the first signed
    /// phase of a direct send or bump through the loop's channel, closing a direct send that is
    /// already final and keeping signed splice sends open until the loop observes them.
    OutsideLoop,
    /// Startup replay before `repair`: leaves `seen` for `repair` and emits nothing.
    Replay,
    /// Startup `repair`: seeds `seen` for open signed sends without raising events.
    Seed,
}

/// Transition intents held across an ambiguous batch failure until a retry confirms durable state.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct AmbiguousSendIntent {
    pending_broadcast: Option<OnchainOperationId>,
    pending_failed: Option<OnchainSendFailure>,
}

impl AmbiguousSendIntent {
    const fn is_empty(self) -> bool {
        self.pending_broadcast.is_none() && self.pending_failed.is_none()
    }
}

/// What the wallet keeps in memory of its sends.
#[derive(Clone, Default)]
pub(crate) struct Sends {
    /// Attempts that LDK accepted (`splice_out` returned `Ok`, or LDK held live state for them at
    /// start or while running). While running, an accepted attempt ends only by the two-case rule.
    accepted: Arc<Mutex<HashSet<UserSpliceId>>>,
    /// Transition intents from ambiguous batch failures, released once retry reads durable state.
    ambiguous: Arc<Mutex<HashMap<OnchainSendId, AmbiguousSendIntent>>>,
    /// Delivers transitions recorded outside the event loop (`Failed`, and the first signed phase
    /// of a direct send or bump) to the loop's broadcast.
    events: Arc<Mutex<Option<mpsc::UnboundedSender<OnchainSendEvent>>>>,
    /// One per send, held across every read, question to LDK and write that changes its record.
    locks: Arc<Mutex<HashMap<OnchainSendId, Weak<tokio::sync::Mutex<()>>>>>,
    /// Those for which [`SendView::is_open`] held when last asked about. The repair at start fills it.
    open: Arc<Mutex<HashSet<OnchainSendId>>>,
    /// Each send's attempts that LDK has reported ended since the start, kept until the send
    /// settles out of `Negotiating`.
    reported: Arc<Mutex<HashMap<OnchainSendId, Vec<Ended>>>>,
    /// Last derived phase and txid observed for open signed sends (left as is if undecodable).
    seen: Arc<Mutex<HashMap<OnchainSendId, SeenSigned>>>,
}

/// Held by the one task that may change the record of `id`. Whoever holds one waits for no other and
/// never for the splice slot, whose holder may be waiting for this one.
#[derive(Debug)]
pub(crate) struct SendLock {
    pub(crate) id: OnchainSendId,
    _held: OwnedMutexGuard<()>,
}

/// A `SpliceNegotiationFailed` report withheld until `EventCommit::release()` publishes it
/// strictly after LDK drains `ChannelManager::pending_events`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PendingSpliceReport {
    pub(crate) id: OnchainSendId,
    ended: Ended,
}

/// Phase 1 durable outcome for an owning-send splice event.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct Phase1OnchainOutcome {
    pub(crate) pending_report: Option<PendingSpliceReport>,
}

/// Whether `change_asked_send` executes `broadcast_prepared` inline or defers `(id, op_id)` to
/// Phase 2 immediately after `write_onchain_send` succeeds.
enum BroadcastMode<'a> {
    Defer(&'a mut Vec<(OnchainSendId, OnchainOperationId)>),
    Immediate,
}

impl Sends {
    pub(crate) async fn lock(&self, id: OnchainSendId) -> SendLock {
        let lock = {
            let mut locks = self.locks.lock().unwrap_or_else(PoisonError::into_inner);
            locks.retain(|_, lock| lock.strong_count() > 0);
            let known = locks.get(&id).and_then(Weak::upgrade);
            known.unwrap_or_else(|| {
                let new = Arc::default();
                locks.insert(id, Arc::downgrade(&new));
                new
            })
        };
        SendLock {
            id,
            _held: lock.lock_owned().await,
        }
    }

    fn accept(&self, user_splice_id: UserSpliceId) {
        let mut accepted = self.accepted.lock().unwrap_or_else(PoisonError::into_inner);
        accepted.insert(user_splice_id);
    }

    #[cfg(test)]
    pub(crate) fn accept_for_test(&self, user_splice_id: UserSpliceId) {
        self.accept(user_splice_id);
    }

    fn accepted_of(&self, send: &OnchainSend) -> Vec<UserSpliceId> {
        let accepted = self.accepted.lock().unwrap_or_else(PoisonError::into_inner);
        send.user_splice_ids()
            .into_iter()
            .filter(|splice| accepted.contains(splice))
            .collect()
    }

    fn open(&self) -> Vec<OnchainSendId> {
        let open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        open.iter().copied().collect()
    }

    pub(crate) fn open_ids(&self) -> Vec<OnchainSendId> {
        self.open()
    }

    pub(crate) fn set_open(&self, held: &SendLock, is_open: bool) {
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        if is_open {
            open.insert(held.id);
        } else {
            open.remove(&held.id);
        }
    }

    fn reported(&self, held: &SendLock) -> Vec<Ended> {
        self.reported_of(held.id)
    }

    fn reported_of(&self, id: OnchainSendId) -> Vec<Ended> {
        let reported = self.reported.lock().unwrap_or_else(PoisonError::into_inner);
        reported.get(&id).cloned().unwrap_or_default()
    }

    /// Whether a task holds or waits for the lock of `id`.
    fn is_locked(&self, id: OnchainSendId) -> bool {
        let locks = self.locks.lock().unwrap_or_else(PoisonError::into_inner);
        locks.get(&id).is_some_and(|lock| lock.strong_count() > 0)
    }

    fn report(&self, held: &SendLock, ended: Ended) {
        self.report_by_id(held.id, ended);
    }

    fn report_by_id(&self, id: OnchainSendId, ended: Ended) {
        let mut reported = self.reported.lock().unwrap_or_else(PoisonError::into_inner);
        let of_send = reported.entry(id).or_default();
        if let Some(existing) = of_send
            .iter_mut()
            .find(|existing| existing.user_splice_id == ended.user_splice_id)
        {
            *existing = ended;
        } else {
            of_send.push(ended);
        }
    }

    pub(crate) fn publish_report(&self, report: PendingSpliceReport) {
        self.accept(report.ended.user_splice_id);
        self.report_by_id(report.id, report.ended);
    }

    pub(crate) fn attach_events(&self) -> mpsc::UnboundedReceiver<OnchainSendEvent> {
        let (sender, receiver) = mpsc::unbounded_channel();
        let mut events = self.events.lock().unwrap_or_else(PoisonError::into_inner);
        *events = Some(sender);
        receiver
    }

    pub(crate) fn emit(&self, event: OnchainSendEvent) {
        let events = self.events.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(sender) = events.as_ref() {
            let _ = sender.send(event);
        }
    }

    pub(crate) fn is_open(&self, held: &SendLock) -> bool {
        let open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        open.contains(&held.id)
    }

    fn clear_seen(&self, held: &SendLock) {
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        seen.remove(&held.id);
    }

    fn record_ambiguous(&self, held: &SendLock, intent: AmbiguousSendIntent) {
        if intent.is_empty() {
            return;
        }
        let mut ambiguous = self
            .ambiguous
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let entry = ambiguous.entry(held.id).or_default();
        if intent.pending_broadcast.is_some() {
            entry.pending_broadcast = intent.pending_broadcast;
        }
        if intent.pending_failed.is_some() {
            entry.pending_failed = intent.pending_failed;
        }
    }

    fn take_ambiguous(&self, held: &SendLock) -> Option<AmbiguousSendIntent> {
        let mut ambiguous = self
            .ambiguous
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        ambiguous.remove(&held.id)
    }

    pub(crate) fn seed_seen(&self, held: &SendLock, seen_state: Option<SeenSigned>) {
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        match seen_state {
            None => {
                seen.remove(&held.id);
            }
            Some(seen_state) => {
                seen.insert(held.id, seen_state);
            }
        }
    }

    /// Updates `seen` for `held`'s send and reports whether `(phase, txid)` differs from the last seen.
    pub(crate) fn observe_seen(&self, held: &SendLock, current: SeenSigned, retain: Seen) -> bool {
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        let previous = match retain {
            Seen::Drop => seen.remove(&held.id),
            Seen::Keep => seen.insert(held.id, current),
        };
        previous != Some(current)
    }

    /// Drops in-memory settlement tracking once `send` is no longer `Negotiating`.
    pub(crate) fn clear_settled(&self, held: &SendLock, send: &OnchainSend) {
        let mut reported = self.reported.lock().unwrap_or_else(PoisonError::into_inner);
        reported.remove(&held.id);
        let mut accepted = self.accepted.lock().unwrap_or_else(PoisonError::into_inner);
        for splice in send.user_splice_ids() {
            accepted.remove(&splice);
        }
    }
}

/// A page of the records' ids, newest first.
struct Page {
    ids: Vec<OnchainSendId>,
    /// The keys that are not ids.
    unreadable: usize,
    next: Option<PageToken>,
}

/// The send a splice belongs to.
enum Owner {
    /// None of the readable records; the splice may be of one of the `unreadable`.
    NoneReadable {
        unreadable: usize,
    },
    Send(SendLock, Box<OnchainSend>),
}

/// The record of a send, as an event or the repair at start finds it.
enum Stored {
    Missing,
    Send(Box<OnchainSend>),
    Unreadable,
}

/// What other open sends hold back or duplicate a new send (spec 03, Sends on chain).
pub(crate) struct OtherSends {
    pub(crate) duplicate: Option<Box<OnchainPayment>>,
    pub(crate) negotiating: Vec<UserSpliceId>,
}

/// What settling asks of LDK Node for a send, plus rebroadcast when a prepared direct send is
/// reconciled.
pub(crate) trait SendOracle {
    type Error: From<KvError>;

    fn ask(
        &self,
        id: OnchainSendId,
        query: SendQuery,
    ) -> impl Future<Output = Result<SendView, Self::Error>>;

    fn broadcast_prepared(
        &self,
        id: OnchainSendId,
        op_id: OnchainOperationId,
    ) -> impl Future<Output = Result<(), Self::Error>>;
}

/// Whether `send` is in `Sends::open` once this observation of it is applied. Outside the loop an
/// open splice send stays open, so that the loop observes its final transition.
#[expect(
    clippy::fn_params_excessive_bools,
    reason = "the transition flags the caller derives from the send before and after"
)]
fn will_stay_open(
    was_open: bool,
    send: &OnchainSend,
    signed_open: bool,
    direct_signed_now: bool,
    direct_bump_signed_now: bool,
    observe: &Observe<'_>,
) -> bool {
    if matches!(send.recorded, Recorded::Negotiating) {
        return true;
    }
    match observe {
        Observe::Collect(_) | Observe::Replay | Observe::Seed => signed_open,
        Observe::OutsideLoop => {
            if matches!(send.recorded, Recorded::Failed(_))
                || direct_signed_now
                || direct_bump_signed_now
            {
                signed_open
            } else {
                signed_open || was_open
            }
        }
    }
}

/// Whether a send in `state` with LDK answer `view` may still confirm.
fn may_still_confirm(state: &OnchainSendState, send: &OnchainSend, view: &SendView) -> bool {
    match state {
        OnchainSendState::Failed(_) => false,
        OnchainSendState::Negotiating => true,
        OnchainSendState::Signed(signed) => match signed.state {
            SignedState::Confirmed { .. } => false,
            SignedState::Confirming => true,
            SignedState::Conflicted => view.is_signed_open(send),
        },
    }
}

/// Encodes `send` into a `BatchOp::Put` for `tender / onchain_payments / <id>`.
pub(crate) fn write_onchain_send_op(id: OnchainSendId, send: &OnchainSend) -> BatchOp {
    put_op(ONCHAIN_PAYMENTS_SECONDARY, id.to_string(), encode(send))
}

struct AmbiguousSendGuard<'a> {
    committed: bool,
    held: &'a SendLock,
    intent: AmbiguousSendIntent,
    keep_open_on_abort: bool,
    sends: &'a Sends,
}

impl Drop for AmbiguousSendGuard<'_> {
    fn drop(&mut self) {
        if !self.committed {
            if self.keep_open_on_abort {
                self.sends.set_open(self.held, true);
            }
            self.sends.record_ambiguous(self.held, self.intent);
        }
    }
}

impl KvStore {
    /// Reads and decodes `tender / onchain_payments / <id_hex>`.
    pub(crate) async fn onchain_send(
        &self,
        id: OnchainSendId,
    ) -> Result<Option<OnchainSend>, KvError> {
        let key = id.to_string();
        let bytes = self
            .read_optional(PRIMARY, ONCHAIN_PAYMENTS_SECONDARY, &key)
            .await
            .map_err(|source| read_error(ONCHAIN_PAYMENTS_SECONDARY, &key, source))?;
        bytes
            .as_deref()
            .map(decode)
            .transpose()
            .map_err(|source| KvError::CorruptRecord {
                primary: PRIMARY,
                secondary: ONCHAIN_PAYMENTS_SECONDARY,
                key: key.into(),
                source,
            })
    }

    pub(crate) async fn write_onchain_send(
        &self,
        held: &SendLock,
        send: &OnchainSend,
    ) -> Result<(), KvError> {
        let key = held.id.to_string();
        self.write(PRIMARY, ONCHAIN_PAYMENTS_SECONDARY, &key, encode(send))
            .await
            .map_err(|source| {
                kv_io(
                    KvOperation::Write {
                        primary: PRIMARY.to_string(),
                        secondary: ONCHAIN_PAYMENTS_SECONDARY.to_string(),
                        key,
                    },
                    source,
                )
            })
    }

    /// The record of `held`'s send, passing over an undecodable one (spec 04).
    async fn stored_onchain_send(&self, held: &SendLock) -> Result<Stored, KvError> {
        self.stored_record(held.id).await
    }

    async fn stored_record(&self, id: OnchainSendId) -> Result<Stored, KvError> {
        match self.onchain_send(id).await {
            Err(KvError::CorruptRecord { source, .. }) => {
                log::warn!(
                    "passing over undecodable record \
                     {PRIMARY}/{ONCHAIN_PAYMENTS_SECONDARY}/{id}: {source}"
                );
                Ok(Stored::Unreadable)
            }
            Err(error) => Err(error),
            Ok(None) => Ok(Stored::Missing),
            Ok(Some(send)) => Ok(Stored::Send(Box::new(send))),
        }
    }

    /// Changes `send`, read under `held`, by what `oracle` returns for its attempts, unless
    /// `change` is `None`; returns it as it is then, with that answer.
    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "coordinates atomic send/activity batching, reported-splice clearing, corrupt-prepared handling, and ambiguous retry intents"
    )]
    async fn change_asked_send_with<O: SendOracle<Error = SettleError>>(
        &self,
        activity: &ActivityStore,
        held: &SendLock,
        send: OnchainSend,
        observe: Observe<'_>,
        broadcast_mode: BroadcastMode<'_>,
        clear_reported_pending: &[UserSpliceId],
        oracle: &O,
        change: impl FnOnce(OnchainSend, &SendView) -> Option<OnchainSend>,
    ) -> Result<(OnchainSend, SendView), SettleError> {
        let mut observe = observe;
        let mut broadcast_mode = broadcast_mode;
        let was_negotiating = send.recorded == Recorded::Negotiating;
        let pending_direct_op = send.pending_direct_op_id(held.id);
        let was_pending_direct_bump = send.pending_direct_bump();
        let was_open = self.onchain_sends.is_open(held);
        let mut view = oracle.ask(held.id, send.query(held.id)).await?;
        let prior_closed_seen = (!was_open).then(|| send.stored_seen(&view)).flatten();
        let changed = change(send.clone(), &view);

        if view.direct.prepared == PreparedState::Corrupt {
            let send = match changed {
                None => {
                    if let Some(intent) = self.onchain_sends.take_ambiguous(held)
                        && let Some(reason) = intent.pending_failed
                        && !was_negotiating
                        && send.recorded == Recorded::Failed(reason)
                    {
                        match &mut observe {
                            Observe::Collect(events) => {
                                events.push(OnchainSendEvent::Failed {
                                    id: held.id,
                                    reason,
                                });
                            }
                            Observe::OutsideLoop => {
                                self.onchain_sends.emit(OnchainSendEvent::Failed {
                                    id: held.id,
                                    reason,
                                });
                            }
                            Observe::Replay | Observe::Seed => {}
                        }
                    }
                    send
                }
                Some(changed) => {
                    let pending_failed =
                        if was_negotiating && let Recorded::Failed(reason) = changed.recorded {
                            Some(reason)
                        } else {
                            None
                        };
                    let mut guard = AmbiguousSendGuard {
                        committed: false,
                        held,
                        intent: AmbiguousSendIntent {
                            pending_broadcast: None,
                            pending_failed,
                        },
                        keep_open_on_abort: true,
                        sends: &self.onchain_sends,
                    };
                    self.write_onchain_send(held, &changed).await?;
                    guard.committed = true;
                    drop(guard);
                    let _ = self.onchain_sends.take_ambiguous(held);
                    if let Some(reason) = pending_failed
                        && let Observe::Collect(ref mut events) = observe
                    {
                        events.push(OnchainSendEvent::Failed {
                            id: held.id,
                            reason,
                        });
                    }
                    changed
                }
            };
            if !clear_reported_pending.is_empty() && matches!(send.recorded, Recorded::Failed(_)) {
                view.splices
                    .pending
                    .retain(|splice| !clear_reported_pending.contains(splice));
            }
            log::warn!(
                "passing over send {} with corrupt prepared transaction record",
                held.id
            );
            self.onchain_sends.set_open(held, false);
            return Ok((send, view));
        }

        let send_was_changed = changed.is_some();
        let send = changed.unwrap_or(send);
        if !clear_reported_pending.is_empty() && matches!(send.recorded, Recorded::Failed(_)) {
            // `SpliceNegotiationFailed` is still in `ChannelManager::pending_events` during
            // Phase 1, so strip already-reported splices once `Recorded::Failed` is durable so
            // `os_<id>` writes `Failed, finalized: true` in one KV write and closes the send.
            view.splices
                .pending
                .retain(|splice| !clear_reported_pending.contains(splice));
        }
        let mut pending_broadcast = if send_was_changed
            && let Some(op_id) = pending_direct_op
            && matches!(view.direct.prepared, PreparedState::Found(_))
            && send.pending_direct_op_id(held.id).is_none()
        {
            Some((held.id, op_id))
        } else {
            None
        };
        let pending_failed = if send_was_changed
            && was_negotiating
            && let Recorded::Failed(reason) = send.recorded
        {
            Some(reason)
        } else {
            None
        };

        let strict = !matches!(observe, Observe::OutsideLoop);
        // A send that was already closed may have had its row folded into the checkpoint.
        let write_mode = if was_negotiating || was_open || view.is_open(&send) {
            OnchainSendWriteMode::Upsert
        } else {
            OnchainSendWriteMode::UpdateExistingOnly
        };
        let signed_open = view.is_signed_open(&send);
        let direct_signed_now = was_negotiating
            && matches!(send.attempt.kind, AttemptKind::Direct { .. })
            && send.attempt.built.is_some();
        let direct_bump_signed_now = was_pending_direct_bump.is_some()
            && send.pending_direct_bump().is_none()
            && send.latest_direct_bump() == was_pending_direct_bump;
        let stays_open = will_stay_open(
            was_open,
            &send,
            signed_open,
            direct_signed_now,
            direct_bump_signed_now,
            &observe,
        );
        let finalization = if stays_open {
            OnchainSendFinalization::Defer
        } else {
            OnchainSendFinalization::Allow
        };
        let extra_ops = if send_was_changed {
            vec![write_onchain_send_op(held.id, &send)]
        } else {
            Vec::new()
        };
        let on_pre_commit = if strict {
            PreCommitActivityFailure::AbortBatch
        } else {
            PreCommitActivityFailure::CommitExtraOpsOnly
        };

        let mut guard = AmbiguousSendGuard {
            committed: false,
            held,
            intent: AmbiguousSendIntent {
                pending_broadcast: pending_broadcast.map(|(_, op_id)| op_id),
                pending_failed,
            },
            keep_open_on_abort: send_was_changed || was_open || stays_open,
            sends: &self.onchain_sends,
        };
        activity::record_onchain_send_with_ops(
            activity,
            held.id,
            &send,
            &view,
            write_mode,
            finalization,
            activity::unix_now_secs(),
            extra_ops,
            on_pre_commit,
        )
        .await
        .map_err(|err| match err {
            ModifyBatchError::Activity(source) => SettleError::Activity {
                id: held.id,
                source: Box::new(source),
            },
            ModifyBatchError::BatchWrite(source) => SettleError::Kv(source),
        })?;
        guard.committed = true;
        drop(guard);

        let prior_ambiguous = self.onchain_sends.take_ambiguous(held);
        let mut captured_failed = false;
        if !send_was_changed && let Some(intent) = prior_ambiguous {
            if let Some(op_id) = intent.pending_broadcast
                && send.pending_direct_op_id(held.id).is_none()
                && send.rebroadcast_direct_op_id(held.id) == Some(op_id)
            {
                pending_broadcast = Some((held.id, op_id));
            }
            if let Some(reason) = intent.pending_failed
                && !was_negotiating
                && send.recorded == Recorded::Failed(reason)
            {
                match &mut observe {
                    Observe::Collect(events) => {
                        events.push(OnchainSendEvent::Failed {
                            id: held.id,
                            reason,
                        });
                        captured_failed = true;
                    }
                    Observe::OutsideLoop => {
                        self.onchain_sends.emit(OnchainSendEvent::Failed {
                            id: held.id,
                            reason,
                        });
                        captured_failed = true;
                    }
                    Observe::Replay | Observe::Seed => {}
                }
            }
        }

        if let Some((id, op_id)) = pending_broadcast {
            match broadcast_mode {
                BroadcastMode::Defer(ref mut deferred) => deferred.push((id, op_id)),
                BroadcastMode::Immediate => oracle.broadcast_prepared(id, op_id).await?,
            }
        }
        self.record_open_and_observe(
            held,
            &send,
            &view,
            was_negotiating,
            captured_failed,
            direct_signed_now,
            direct_bump_signed_now,
            stays_open,
            prior_closed_seen,
            observe,
        );
        Ok((send, view))
    }

    #[expect(
        clippy::fn_params_excessive_bools,
        clippy::too_many_arguments,
        reason = "keeps prior transition flags together for open/seen event reconciliation"
    )]
    fn record_open_and_observe(
        &self,
        held: &SendLock,
        send: &OnchainSend,
        view: &SendView,
        was_negotiating: bool,
        captured_failed: bool,
        direct_signed_now: bool,
        direct_bump_signed_now: bool,
        stays_open: bool,
        prior_closed_seen: Option<SeenSigned>,
        observe: Observe<'_>,
    ) {
        // After the write: a send whose change was not recorded stays open.
        let signed_open = view.is_signed_open(send);
        let keep_open = view.is_open(send);
        let retain_seen = if keep_open { Seen::Keep } else { Seen::Drop };
        if matches!(send.recorded, Recorded::Negotiating) {
            for splice in view
                .splices
                .pending
                .iter()
                .chain(&view.splices.candidates)
                .chain(&view.splices.live_rounds)
            {
                self.onchain_sends.accept(*splice);
            }
        } else {
            self.onchain_sends.clear_settled(held, send);
        }
        self.onchain_sends.set_open(held, stays_open);
        match observe {
            Observe::Collect(events) => match send.shown(view) {
                OnchainSendState::Failed(_) | OnchainSendState::Negotiating => {
                    self.onchain_sends.clear_seen(held);
                    if !captured_failed
                        && was_negotiating
                        && let Recorded::Failed(reason) = send.recorded
                    {
                        events.push(OnchainSendEvent::Failed {
                            id: held.id,
                            reason,
                        });
                    }
                }
                OnchainSendState::Signed(signed) => {
                    let current = SeenSigned {
                        phase: SignedPhase::from(signed.state),
                        txid: signed.version.txid,
                    };
                    if prior_closed_seen == Some(current) {
                        self.onchain_sends
                            .seed_seen(held, keep_open.then_some(current));
                    } else if self.onchain_sends.observe_seen(held, current, retain_seen) {
                        events.push(current.phase.event(held.id, current.txid));
                    }
                }
            },
            Observe::OutsideLoop => {
                if was_negotiating && let Recorded::Failed(reason) = send.recorded {
                    self.onchain_sends.clear_seen(held);
                    self.onchain_sends.emit(OnchainSendEvent::Failed {
                        id: held.id,
                        reason,
                    });
                } else if (direct_signed_now || direct_bump_signed_now)
                    && let OnchainSendState::Signed(signed) = send.shown(view)
                {
                    let current = SeenSigned {
                        phase: SignedPhase::from(signed.state),
                        txid: signed.version.txid,
                    };
                    if self.onchain_sends.observe_seen(held, current, retain_seen) {
                        self.onchain_sends
                            .emit(current.phase.event(held.id, current.txid));
                    }
                } else if let Some(seen_state) = prior_closed_seen
                    && signed_open
                {
                    self.onchain_sends.seed_seen(held, Some(seen_state));
                }
            }
            Observe::Replay => {}
            Observe::Seed => match send.shown(view) {
                OnchainSendState::Failed(_) | OnchainSendState::Negotiating => {
                    self.onchain_sends.clear_seen(held);
                }
                OnchainSendState::Signed(signed) => {
                    let seen_state = keep_open.then(|| SeenSigned {
                        phase: SignedPhase::from(signed.state),
                        txid: signed.version.txid,
                    });
                    self.onchain_sends.seed_seen(held, seen_state);
                }
            },
        }
    }

    async fn settle_onchain_send_with<O: SendOracle<Error = SettleError>>(
        &self,
        activity: &ActivityStore,
        id: OnchainSendId,
        queued: Queued,
        observe: Observe<'_>,
        broadcast_mode: BroadcastMode<'_>,
        oracle: &O,
    ) -> Result<Option<(OnchainSend, SendView, bool)>, SettleError> {
        // Held from before the read: an answer older than another task's write could fail what it
        // signed.
        let held = self.onchain_sends.lock(id).await;
        match self.stored_onchain_send(&held).await? {
            Stored::Missing => {
                self.onchain_sends.clear_seen(&held);
                self.onchain_sends.set_open(&held, false);
                Ok(None)
            }
            Stored::Unreadable => Ok(None),
            Stored::Send(send) => {
                let was_pending_direct = send.pending_direct_op_id(id).is_some();
                let (settled, view) = self
                    .settle_held_send_with(
                        activity,
                        &held,
                        *send,
                        None,
                        queued,
                        observe,
                        broadcast_mode,
                        oracle,
                    )
                    .await?;
                let already_broadcast =
                    was_pending_direct && matches!(view.direct.prepared, PreparedState::Found(_));
                Ok(Some((settled, view, already_broadcast)))
            }
        }
    }

    /// Settles the send of `id`, if its record can be read. An attempt ends in no other way.
    async fn settle_onchain_send<O: SendOracle<Error = SettleError>>(
        &self,
        activity: &ActivityStore,
        id: OnchainSendId,
        queued: Queued,
        observe: Observe<'_>,
        oracle: &O,
    ) -> Result<Option<(OnchainSend, SendView, bool)>, SettleError> {
        self.settle_onchain_send_with(
            activity,
            id,
            queued,
            observe,
            BroadcastMode::Immediate,
            oracle,
        )
        .await
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "keeps activity store alongside lock, send, settle mode, broadcast mode, and oracle"
    )]
    async fn settle_held_send_with<O: SendOracle<Error = SettleError>>(
        &self,
        activity: &ActivityStore,
        held: &SendLock,
        send: OnchainSend,
        ended: Option<EndedAttempt>,
        queued: Queued,
        observe: Observe<'_>,
        broadcast_mode: BroadcastMode<'_>,
        oracle: &O,
    ) -> Result<(OnchainSend, SendView), SettleError> {
        let mut reported = self.onchain_sends.reported(held);
        if queued == Queued::SinceTheStart
            && let Some(EndedAttempt::Splice(local_ended)) = ended
        {
            if let Some(existing) = reported
                .iter_mut()
                .find(|existing| existing.user_splice_id == local_ended.user_splice_id)
            {
                *existing = local_ended;
            } else {
                reported.push(local_ended);
            }
        }
        let clear_reported_pending: Vec<UserSpliceId> =
            if queued == Queued::SinceTheStart && matches!(ended, Some(EndedAttempt::Splice(_))) {
                reported.iter().map(|entry| entry.user_splice_id).collect()
            } else {
                Vec::new()
            };
        let accepted = self.onchain_sends.accepted_of(&send);
        let mode = match queued {
            Queued::BeforeTheStart => Settle::AtStart,
            Queued::SinceTheStart => Settle::Live {
                accepted: &accepted,
                reported: &reported,
            },
        };
        self.change_asked_send_with(
            activity,
            held,
            send,
            observe,
            broadcast_mode,
            &clear_reported_pending,
            oracle,
            |send, view| send.settled(view, ended, mode),
        )
        .await
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "keeps activity store alongside lock, send, settle mode, and oracle"
    )]
    pub(crate) async fn settle_held_send<O: SendOracle<Error = SettleError>>(
        &self,
        activity: &ActivityStore,
        held: &SendLock,
        send: OnchainSend,
        ended: Option<EndedAttempt>,
        queued: Queued,
        observe: Observe<'_>,
        oracle: &O,
    ) -> Result<(OnchainSend, SendView), SettleError> {
        self.settle_held_send_with(
            activity,
            held,
            send,
            ended,
            queued,
            observe,
            BroadcastMode::Immediate,
            oracle,
        )
        .await
    }

    /// Settles every open send other than `skip`, deferring prepared direct broadcasts when asked.
    async fn settle_open_sends_with<O: SendOracle<Error = SettleError>>(
        &self,
        activity: &ActivityStore,
        skip: Option<OnchainSendId>,
        queued: Queued,
        mut events: Option<&mut Vec<OnchainSendEvent>>,
        mut deferred_broadcasts: Option<&mut Vec<(OnchainSendId, OnchainOperationId)>>,
        oracle: &O,
    ) -> Result<(), SettleError> {
        for id in self.onchain_sends.open() {
            if skip != Some(id) {
                let observe = match events.as_deref_mut() {
                    Some(events) => Observe::Collect(events),
                    None => Observe::Replay,
                };
                let broadcast_mode = match deferred_broadcasts.as_deref_mut() {
                    Some(deferred) => BroadcastMode::Defer(deferred),
                    None => BroadcastMode::Immediate,
                };
                self.settle_onchain_send_with(
                    activity,
                    id,
                    queued,
                    observe,
                    broadcast_mode,
                    oracle,
                )
                .await?;
            }
        }
        Ok(())
    }

    /// Settles every open send other than `skip`.
    async fn settle_open_sends<O: SendOracle<Error = SettleError>>(
        &self,
        activity: &ActivityStore,
        skip: Option<OnchainSendId>,
        queued: Queued,
        events: Option<&mut Vec<OnchainSendEvent>>,
        oracle: &O,
    ) -> Result<(), SettleError> {
        self.settle_open_sends_with(activity, skip, queued, events, None, oracle)
            .await
    }

    pub(crate) async fn has_negotiating_onchain_send(&self) -> Result<bool, KvError> {
        for id in self.onchain_sends.open() {
            let held = self.onchain_sends.lock(id).await;
            if let Stored::Send(send) = self.stored_onchain_send(&held).await?
                && send.recorded == Recorded::Negotiating
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Current `user_splice_id` of every open splice-out send other than `skip` whose record is
    /// still `Negotiating`, without settling or failing on undecodable records.
    pub(crate) async fn negotiating_onchain_sends(
        &self,
        skip: Option<OnchainSendId>,
    ) -> Result<Vec<UserSpliceId>, KvError> {
        let mut negotiating = Vec::new();
        for id in self.onchain_sends.open() {
            if skip == Some(id) {
                continue;
            }
            let held = self.onchain_sends.lock(id).await;
            if let Stored::Send(send) = self.stored_onchain_send(&held).await?
                && send.recorded == Recorded::Negotiating
                && let Some(user_splice_id) = send.current_user_splice_id()
            {
                negotiating.push(user_splice_id);
            }
        }
        Ok(negotiating)
    }

    /// Settles every open `Negotiating` send other than `skip`, returning the current
    /// `user_splice_id` of each splice-out that remains `Negotiating`.
    pub(crate) async fn settle_other_negotiating_onchain_sends<
        O: SendOracle<Error = SettleError>,
    >(
        &self,
        activity: &ActivityStore,
        skip: Option<OnchainSendId>,
        oracle: &O,
    ) -> Result<Vec<UserSpliceId>, SettleError> {
        Ok(self
            .settle_and_check_other_onchain_sends(activity, skip, None, oracle)
            .await?
            .negotiating)
    }

    /// Settles every open `Negotiating` send other than `skip`, and if `match_request` is given,
    /// returns any other open send to the same address and amount that may still confirm.
    pub(crate) async fn settle_and_check_other_onchain_sends<O: SendOracle<Error = SettleError>>(
        &self,
        activity: &ActivityStore,
        skip: Option<OnchainSendId>,
        match_request: Option<&Request>,
        oracle: &O,
    ) -> Result<OtherSends, SettleError> {
        let mut negotiating = Vec::new();
        let mut duplicate = None;
        for id in self.onchain_sends.open() {
            if skip == Some(id) {
                continue;
            }
            let held = self.onchain_sends.lock(id).await;
            match self.stored_onchain_send(&held).await? {
                Stored::Missing => {
                    self.onchain_sends.clear_seen(&held);
                    self.onchain_sends.set_open(&held, false);
                }
                Stored::Send(send) => {
                    let matches_target = match_request.is_some_and(|target| {
                        send.request.address == target.address
                            && send.request.amount == target.amount
                    });
                    if send.recorded == Recorded::Negotiating {
                        let (settled, view) = self
                            .settle_held_send(
                                activity,
                                &held,
                                *send,
                                None,
                                Queued::SinceTheStart,
                                Observe::OutsideLoop,
                                oracle,
                            )
                            .await?;
                        if view.direct.prepared == PreparedState::Corrupt {
                            continue;
                        }
                        if settled.recorded == Recorded::Negotiating
                            && let Some(user_splice_id) = settled.current_user_splice_id()
                        {
                            negotiating.push(user_splice_id);
                        }
                        if matches_target && duplicate.is_none() {
                            let payment = settled.payment(id, &view);
                            if may_still_confirm(&payment.state, &settled, &view) {
                                duplicate = Some(Box::new(payment));
                            }
                        }
                    } else if matches_target && duplicate.is_none() {
                        let view = oracle.ask(id, send.query(id)).await?;
                        if view.direct.prepared == PreparedState::Corrupt {
                            log::warn!(
                                "passing over send {id} with corrupt prepared transaction record"
                            );
                            self.onchain_sends.set_open(&held, false);
                            continue;
                        }
                        let payment = send.payment(id, &view);
                        if may_still_confirm(&payment.state, &send, &view) {
                            duplicate = Some(Box::new(payment));
                        }
                    }
                }
                // Fail open: the duplicate scan is best-effort on top of the `id` guarantee
                // (spec 03, Failure modes).
                Stored::Unreadable => {}
            }
        }
        Ok(OtherSends {
            duplicate,
            negotiating,
        })
    }

    /// What [`Self::settle_and_check_other_onchain_sends`] would return for every open send, taking
    /// no send's lock and changing nothing. A send whose lock is in use is taken as its record
    /// reads: LDK may not have it yet, so settling it could fail it.
    pub(crate) async fn inspect_other_onchain_sends_readonly<O: SendOracle<Error = SettleError>>(
        &self,
        match_request: Option<&Request>,
        oracle: &O,
    ) -> Result<OtherSends, SettleError> {
        let mut negotiating = Vec::new();
        let mut duplicate = None;
        for id in self.onchain_sends.open() {
            let Stored::Send(send) = self.stored_record(id).await? else {
                continue;
            };
            let matches_target = duplicate.is_none()
                && match_request.is_some_and(|target| {
                    send.request.address == target.address && send.request.amount == target.amount
                });
            let was_negotiating = send.recorded == Recorded::Negotiating;
            if !was_negotiating && !matches_target {
                continue;
            }
            let accepted = self.onchain_sends.accepted_of(&send);
            // Checked before and after `oracle.ask`: a send unlocked before `ask` already finished
            // calling LDK, and one locked during `ask` could have written `Negotiating` before it.
            let was_locked = self.onchain_sends.is_locked(id);
            let view = oracle.ask(id, send.query(id)).await?;
            if view.direct.prepared == PreparedState::Corrupt {
                log::warn!("passing over send {id} with corrupt prepared transaction record");
                continue;
            }
            let send = if was_negotiating && !was_locked && !self.onchain_sends.is_locked(id) {
                let reported = self.onchain_sends.reported_of(id);
                let mode = Settle::Live {
                    accepted: &accepted,
                    reported: &reported,
                };
                (*send).clone().settled(&view, None, mode).unwrap_or(*send)
            } else {
                *send
            };
            if send.recorded == Recorded::Negotiating
                && let Some(user_splice_id) = send.current_user_splice_id()
            {
                negotiating.push(user_splice_id);
            }
            if matches_target {
                let payment = send.payment(id, &view);
                if may_still_confirm(&payment.state, &send, &view) {
                    duplicate = Some(Box::new(payment));
                }
            }
        }
        Ok(OtherSends {
            duplicate,
            negotiating,
        })
    }

    /// Settles every readable send at start, in any state: a round of one that failed, or an
    /// unrecorded one of one that is signed, can confirm too. Also rebroadcasts any confirming
    /// signed direct send whose broadcast may have been cut short before the stop.
    async fn settle_every_onchain_send<O: SendOracle<Error = SettleError>>(
        &self,
        activity: &ActivityStore,
        oracle: &O,
    ) -> Result<(), SettleError> {
        let mut page = None;
        loop {
            let Page { ids, next, .. } = self.onchain_sends_page(page).await?;
            for id in ids {
                if let Some((send, view, already_broadcast)) = self
                    .settle_onchain_send(
                        activity,
                        id,
                        Queued::BeforeTheStart,
                        Observe::Seed,
                        oracle,
                    )
                    .await?
                    && !already_broadcast
                    && view.direct.prepared != PreparedState::Corrupt
                    && let Some(op_id) = send.rebroadcast_direct_op_id(id)
                    && matches!(
                        send.shown(&view),
                        OnchainSendState::Signed(SignedSend {
                            state: SignedState::Confirming,
                            ..
                        })
                    )
                {
                    oracle.broadcast_prepared(id, op_id).await?;
                }
            }
            if next.is_none() {
                return Ok(());
            }
            page = next;
        }
    }

    /// The send of `held`'s id once it is settled, with what LDK and LDK Node say of it.
    pub(crate) async fn settled_onchain_send<N: SpliceOutNode>(
        &self,
        activity: &ActivityStore,
        held: &SendLock,
        node: &N,
    ) -> Result<Option<(OnchainSend, SendView)>, OnchainSendError> {
        let settled = async {
            match self.onchain_send(held.id).await? {
                None => Ok(None),
                Some(send) => {
                    let (send, view) = self
                        .settle_held_send(
                            activity,
                            held,
                            send,
                            None,
                            Queued::SinceTheStart,
                            Observe::OutsideLoop,
                            &oracle(node),
                        )
                        .await?;
                    if view.direct.prepared == PreparedState::Corrupt {
                        return Err(SettleError::CorruptPrepared {
                            id: held.id,
                            version: send
                                .pending_direct_op_id(held.id)
                                .map_or(0, |op| op.version),
                        });
                    }
                    Ok(Some((send, view)))
                }
            }
        };
        settled
            .await
            .map_err(|source| OnchainSendError::new(held.id, OnchainSendReason::Unread(source)))
    }

    /// What one at `request` under `held`'s id would inherit, once the send is settled.
    async fn prior_of<N: SpliceOutNode>(
        &self,
        activity: &ActivityStore,
        held: &SendLock,
        request: &Request,
        node: &N,
    ) -> Result<Prior, OnchainSendError> {
        let Some((send, view)) = self.settled_onchain_send(activity, held, node).await? else {
            return Ok(Prior::default());
        };
        send.into_prior(held.id, request, &view)
            .map_err(|reason| OnchainSendError::new(held.id, reason))
    }

    /// The lock of the send of `id`, if it is free by the end of `patience`.
    pub(crate) async fn lock_onchain_send(
        &self,
        id: OnchainSendId,
        patience: Patience,
    ) -> Result<SendLock, OnchainSendError> {
        // A lock that is free is taken even once `until` has passed, as a timeout polls first.
        tokio::time::timeout_at(patience.until, self.onchain_sends.lock(id))
            .await
            .map_err(|_| {
                let waited = patience.wait;
                OnchainSendError::new(id, OnchainSendReason::StateUnknown { waited })
            })
    }

    /// An error if a send keeps an attempt at `request` under `id` from beginning now.
    pub(crate) async fn no_onchain_send_in_the_way<N: SpliceOutNode>(
        &self,
        activity: &ActivityStore,
        id: OnchainSendId,
        request: &Request,
        node: &N,
        patience: Patience,
    ) -> Result<(), OnchainSendError> {
        let held = self.lock_onchain_send(id, patience).await?;
        self.prior_of(activity, &held, request, node)
            .await
            .map(drop)
    }

    /// Settles the send of `id` and clears `request` for an attempt under it, if the id is new, or
    /// is of the same request and nothing of it can be paid. No other attempt can begin, and
    /// nothing change the record, until what this returns is dropped.
    pub(crate) async fn clear_onchain_send<N: SpliceOutNode>(
        &self,
        activity: ActivityStore,
        starting: Starting,
        id: OnchainSendId,
        request: Request,
        node: N,
        patience: Patience,
    ) -> Result<Cleared<N>, OnchainSendError> {
        let held = self.lock_onchain_send(id, patience).await?;
        let Prior {
            next_direct_version,
            replaced,
        } = self.prior_of(&activity, &held, &request, &node).await?;
        Ok(Cleared {
            activity,
            held,
            kv: self.clone(),
            next_direct_version,
            node,
            replaced,
            request,
            starting,
        })
    }

    /// The send of `id` as it is now, which this does not change.
    pub(crate) async fn onchain_payment<O: SendOracle>(
        &self,
        id: OnchainSendId,
        oracle: &O,
    ) -> Result<Option<OnchainPayment>, SettleError>
    where
        SettleError: From<O::Error>,
    {
        let _held = self.onchain_sends.lock(id).await;
        let Some(send) = self.onchain_send(id).await? else {
            return Ok(None);
        };
        let view = oracle.ask(id, send.query(id)).await?;
        if view.direct.prepared == PreparedState::Corrupt {
            return Err(SettleError::CorruptPrepared {
                id,
                version: send.pending_direct_op_id(id).map_or(0, |op| op.version),
            });
        }
        Ok(Some(send.payment(id, &view)))
    }

    /// The page after `page`'s, passing over undecodable keys (spec 04).
    async fn onchain_sends_page(&self, page: Option<PageToken>) -> Result<Page, KvError> {
        let listed = self
            .list_page(PRIMARY, ONCHAIN_PAYMENTS_SECONDARY, page)
            .await
            .map_err(|source| {
                kv_io(
                    KvOperation::List {
                        primary: PRIMARY.to_string(),
                        secondary: ONCHAIN_PAYMENTS_SECONDARY.to_string(),
                    },
                    source,
                )
            })?;
        let mut ids = Vec::with_capacity(listed.keys.len());
        let mut unreadable = 0_usize;
        for key in listed.keys {
            if let Some(PaymentHash(id)) = parse_payment_hash_key(&key) {
                ids.push(OnchainSendId(id));
            } else {
                log::warn!(
                    "passing over undecodable key {PRIMARY}/{ONCHAIN_PAYMENTS_SECONDARY}/{key}"
                );
                unreadable += 1;
            }
        }
        Ok(Page {
            ids,
            unreadable,
            next: listed.next_page_token,
        })
    }

    /// The send with an attempt of `user_splice_id`, scanning without `SendLock` and locking only
    /// the candidate to confirm ownership.
    async fn onchain_send_of(&self, user_splice_id: UserSpliceId) -> Result<Owner, KvError> {
        let mut page = None;
        let mut unreadable = 0_usize;
        loop {
            let read = self.onchain_sends_page(page).await?;
            unreadable += read.unreadable;
            for id in read.ids {
                match self.stored_record(id).await? {
                    Stored::Send(send) if send.holds(user_splice_id) => {
                        let held = self.onchain_sends.lock(id).await;
                        match self.stored_onchain_send(&held).await? {
                            Stored::Send(confirmed) if confirmed.holds(user_splice_id) => {
                                return Ok(Owner::Send(held, confirmed));
                            }
                            Stored::Missing | Stored::Send(_) => {}
                            Stored::Unreadable => unreadable += 1,
                        }
                    }
                    Stored::Missing | Stored::Send(_) => {}
                    Stored::Unreadable => unreadable += 1,
                }
            }
            if read.next.is_none() {
                return Ok(Owner::NoneReadable { unreadable });
            }
            page = read.next;
        }
    }
}

fn built(contribution: &SpliceContribution) -> Option<Built> {
    match &contribution.parameters {
        SpliceParameters::In { .. } => None,
        SpliceParameters::Out { outputs } => match outputs.as_slice() {
            [output] => Some(Built {
                amount: Sat(output.amount_sats),
                fee: Sat(contribution.estimated_fee_sats),
            }),
            _ => None,
        },
    }
}

/// The signed rounds LDK lists that carry the wallet's contribution, oldest first.
fn signed_rounds(channels: &[ChannelDetails]) -> impl Iterator<Item = Round> {
    channels
        .iter()
        .filter_map(|channel| channel.splice_details.as_ref())
        .flat_map(|details| &details.candidates)
        .filter_map(|candidate| {
            let SpliceCandidateStatus::Negotiated { txid, .. } = candidate.status else {
                return None;
            };
            let contribution = candidate.contribution.as_ref()?;
            Some(Round {
                user_splice_id: contribution.user_splice_id,
                version: SignedVersion {
                    txid,
                    cost: Some(Cost {
                        fee: Sat(contribution.estimated_fee_sats),
                        rate: FeeRate::from_sat_per_kwu(contribution.feerate_sat_per_kwu),
                    }),
                },
                built: built(contribution),
            })
        })
}

pub(crate) fn is_active_candidate(status: &SpliceCandidateStatus) -> bool {
    match status {
        SpliceCandidateStatus::AwaitingAck { .. }
        | SpliceCandidateStatus::AwaitingSignatures { .. }
        | SpliceCandidateStatus::ConstructingTransaction { .. }
        | SpliceCandidateStatus::WaitingOnLock
        | SpliceCandidateStatus::WaitingOnQuiescence => true,
        SpliceCandidateStatus::Negotiated { .. } => false,
    }
}

/// Waiting or negotiating splice candidates on listed `channels` under any of `user_splice_ids`.
fn active_candidates(
    channels: &[ChannelDetails],
    user_splice_ids: &[UserSpliceId],
) -> Vec<UserSpliceId> {
    let mut active: Vec<UserSpliceId> = channels
        .iter()
        .filter_map(|channel| channel.splice_details.as_ref())
        .flat_map(|details| &details.candidates)
        .filter(|candidate| is_active_candidate(&candidate.status))
        .filter_map(|candidate| candidate.contribution.as_ref()?.user_splice_id)
        .filter(|splice| user_splice_ids.contains(splice))
        .collect();
    active.sort_unstable_by_key(|splice| splice.0);
    active.dedup();
    active
}

fn is_round_beaten_deep(best_height: u32, round: &SpliceOutRound) -> bool {
    match round.status {
        SpliceTxStatus::Conflicted { height, .. } => {
            round.state == SpliceOutRoundState::Dead
                && (best_height + 1).saturating_sub(height) >= ANTI_REORG_DELAY
        }
        SpliceTxStatus::Confirmed { .. } | SpliceTxStatus::Unconfirmed => false,
    }
}

fn read_splices(
    user_splice_ids: Vec<UserSpliceId>,
    best_height: u32,
    channels: &[ChannelDetails],
    is_splice_request_pending: impl Fn(UserSpliceId) -> bool,
    splice_out_rounds: impl Fn(Vec<UserSpliceId>) -> Vec<SpliceOutRound>,
) -> Splices {
    // Read pending, candidates, and per-attempt summaries before combined rounds so a splice
    // signed and closed in between cannot vanish or credit a new round to an older snapshot.
    let pending = user_splice_ids
        .iter()
        .copied()
        .filter(|splice| is_splice_request_pending(*splice))
        .collect();
    let candidates = active_candidates(channels, &user_splice_ids);
    let listed = signed_rounds(channels).collect();
    let per_id = (user_splice_ids.len() > 1).then(|| {
        let mut deep_rounds = Vec::new();
        let mut live_rounds = Vec::new();
        let mut signed_rounds = Vec::new();
        for &splice in &user_splice_ids {
            let id_rounds = splice_out_rounds(vec![splice]);
            if id_rounds
                .iter()
                .any(|round| round.state != SpliceOutRoundState::Dead)
            {
                live_rounds.push(splice);
            }
            if id_rounds
                .iter()
                .any(|round| round.state == SpliceOutRoundState::Signed)
            {
                signed_rounds.push(splice);
            }
            if !id_rounds.is_empty()
                && id_rounds
                    .iter()
                    .all(|round| is_round_beaten_deep(best_height, round))
            {
                deep_rounds.push(splice);
            }
        }
        (deep_rounds, live_rounds, signed_rounds)
    });
    let rounds = splice_out_rounds(user_splice_ids.clone());
    let (deep_rounds, live_rounds, signed_rounds) = per_id.unwrap_or_else(|| {
        let is_deep = !rounds.is_empty()
            && rounds
                .iter()
                .all(|round| is_round_beaten_deep(best_height, round));
        let is_live = rounds
            .iter()
            .any(|round| round.state != SpliceOutRoundState::Dead);
        let is_signed = rounds
            .iter()
            .any(|round| round.state == SpliceOutRoundState::Signed);
        (
            if is_deep {
                user_splice_ids.clone()
            } else {
                Vec::new()
            },
            if is_live {
                user_splice_ids.clone()
            } else {
                Vec::new()
            },
            if is_signed {
                user_splice_ids
            } else {
                Vec::new()
            },
        )
    });
    Splices {
        best_height,
        candidates,
        deep_rounds,
        listed,
        live_rounds,
        pending,
        rounds,
        signed_rounds,
    }
}

/// Whether any `negotiating` send's current attempt still has no round in LDK Node's watch.
/// Callers check this before reading LDK's listed channels so a round created in between shows in
/// one of the two reads (spec 03, Records and restarts).
pub(crate) fn has_unrounded_send(
    negotiating_sends: &[UserSpliceId],
    mut has_round: impl FnMut(UserSpliceId) -> bool,
) -> bool {
    negotiating_sends.iter().any(|&splice| !has_round(splice))
}

/// Asks `node` about the splices of a send, given the ids of all its attempts. Blocks.
pub(crate) fn splices_on_node(node: &Node, user_splice_ids: Vec<UserSpliceId>) -> Splices {
    let best_height = node.status().current_best_block.height;
    let channels = node.list_channels();
    read_splices(
        user_splice_ids,
        best_height,
        &channels,
        |splice| node.splice_request_pending(splice),
        |user_splice_ids| node.splice_out_rounds(user_splice_ids),
    )
}

/// Asks `node` about both the splice-out and direct-send state of one send. Blocks.
pub(crate) fn send_view_on_node(
    node: &Node,
    id: OnchainSendId,
    query: SendQuery,
) -> Result<SendView, SettleError> {
    let onchain = node.onchain_payment();
    let best_height = onchain.best_block_height();
    let splices = if query.user_splice_ids.is_empty() {
        Splices::default()
    } else {
        splices_on_node(node, query.user_splice_ids)
    };
    // Read `prepared` before `fail_stop` so a fail-stop racing with prepare never settles as failed.
    let prepared = match query.direct_op {
        None => PreparedState::Absent,
        Some(op) => match onchain.prepared_onchain_tx(op) {
            Ok(None) => PreparedState::Absent,
            Ok(Some(prepared)) => PreparedState::Found(prepared),
            Err(NodeError::CorruptPreparedOnchainTx) => PreparedState::Corrupt,
            Err(source) => {
                return Err(SettleError::Prepared {
                    id,
                    version: op.version,
                    source,
                });
            }
        },
    };
    Ok(finish_send_view_on_node(
        node,
        best_height,
        splices,
        prepared,
        query.stored_txids,
    ))
}

/// Async counterpart to [`send_view_on_node`] that awaits `prepared_onchain_tx_async` directly
/// without `spawn_blocking` or `Runtime::block_on`.
pub(crate) async fn send_view_on_node_async(
    node: &Node,
    id: OnchainSendId,
    query: SendQuery,
) -> Result<SendView, SettleError> {
    let onchain = node.onchain_payment();
    let best_height = onchain.best_block_height();
    let splices = if query.user_splice_ids.is_empty() {
        Splices::default()
    } else {
        splices_on_node(node, query.user_splice_ids)
    };
    // Read `prepared` before `fail_stop` so a fail-stop racing with prepare never settles as failed.
    let prepared = match query.direct_op {
        None => PreparedState::Absent,
        Some(op) => match onchain.prepared_onchain_tx_async(op).await {
            Ok(None) => PreparedState::Absent,
            Ok(Some(prepared)) => PreparedState::Found(prepared),
            Err(NodeError::CorruptPreparedOnchainTx) => PreparedState::Corrupt,
            Err(source) => {
                return Err(SettleError::Prepared {
                    id,
                    version: op.version,
                    source,
                });
            }
        },
    };
    Ok(finish_send_view_on_node(
        node,
        best_height,
        splices,
        prepared,
        query.stored_txids,
    ))
}

fn finish_send_view_on_node(
    node: &Node,
    best_height: u32,
    splices: Splices,
    prepared: PreparedState,
    stored_txids: Vec<Txid>,
) -> SendView {
    let onchain = node.onchain_payment();
    let fail_stopped = node.fail_stop().is_some();
    let mut tx_statuses = HashMap::new();
    let mut tx_deltas = HashMap::new();
    for txid in stored_txids
        .into_iter()
        .chain(prepared.found().map(|prepared| prepared.txid))
    {
        if !splices.rounds.iter().any(|round| round.txid == txid)
            && !tx_statuses.contains_key(&txid)
            && let Some(status) = onchain.tx_status(&txid)
        {
            tx_statuses.insert(txid, status);
        }
        if !tx_deltas.contains_key(&txid)
            && let Some(delta) = onchain.tx_wallet_delta(&txid)
        {
            tx_deltas.insert(txid, delta);
        }
    }
    for round in &splices.rounds {
        if !tx_deltas.contains_key(&round.txid)
            && let Some(delta) = onchain.tx_wallet_delta(&round.txid)
        {
            tx_deltas.insert(round.txid, delta);
        }
    }
    SendView {
        direct: DirectView {
            best_height,
            fail_stopped,
            prepared,
            tx_statuses,
        },
        splices,
        tx_deltas,
    }
}

fn classify_startup_broadcast(
    id: OnchainSendId,
    op_id: OnchainOperationId,
    result: Result<PreparedBroadcastOutcome, NodeError>,
) -> Result<(), SettleError> {
    match result {
        Ok(PreparedBroadcastOutcome::Broadcast { .. }) => Ok(()),
        Ok(PreparedBroadcastOutcome::Skipped { txid }) => {
            log::info!(
                "skipped startup rebroadcast of direct send {id} (version {}, txid {txid}): \
                 already resolved or blocked",
                op_id.version
            );
            Ok(())
        }
        Err(source @ (NodeError::CorruptPreparedOnchainTx | NodeError::InvalidPaymentId)) => {
            log::warn!(
                "passing over startup rebroadcast of direct send {id} (version {}): {source}",
                op_id.version
            );
            Ok(())
        }
        Err(source) => Err(SettleError::Broadcast {
            id,
            version: op_id.version,
            source,
        }),
    }
}

/// Rebroadcasts a prepared direct send during startup repair. Passes over corrupt or absent
/// records for already-recorded sends; fails start on store or fail-stop errors.
pub(crate) fn broadcast_prepared_on_node(
    node: &Node,
    id: OnchainSendId,
    op_id: OnchainOperationId,
) -> Result<(), SettleError> {
    classify_startup_broadcast(
        id,
        op_id,
        node.onchain_payment().broadcast_prepared_onchain_tx(op_id),
    )
}

/// Best-effort rebroadcast of a prepared direct send on a live path.
pub(crate) fn broadcast_prepared_best_effort(
    node: &Node,
    id: OnchainSendId,
    op_id: OnchainOperationId,
) -> Option<PreparedBroadcastOutcome> {
    match node.onchain_payment().broadcast_prepared_onchain_tx(op_id) {
        Ok(outcome @ PreparedBroadcastOutcome::Broadcast { .. }) => Some(outcome),
        Ok(outcome @ PreparedBroadcastOutcome::Skipped { txid }) => {
            log::info!(
                "skipped rebroadcast of prepared direct send {id} (version {}, txid {txid}): \
                 already resolved or blocked",
                op_id.version
            );
            Some(outcome)
        }
        Err(source) => {
            log::warn!(
                "rebroadcasting prepared direct send {id} (version {}): {source}",
                op_id.version
            );
            None
        }
    }
}

/// Why a send on chain could not be brought up to date.
#[derive(Debug, thiserror::Error)]
pub enum SettleError {
    #[error("recording activity entry for send {id}")]
    Activity {
        id: OnchainSendId,
        #[source]
        source: Box<ActivityStoreError>,
    },
    #[error("asking LDK about send {id}: the task did not finish")]
    Ask {
        id: OnchainSendId,
        #[source]
        source: JoinError,
    },
    #[error("rebroadcasting prepared direct send {id} (version {version})")]
    Broadcast {
        id: OnchainSendId,
        version: u32,
        #[source]
        source: NodeError,
    },
    #[error("LDK Node's prepared transaction record for send {id} (version {version}) is corrupt")]
    CorruptPrepared { id: OnchainSendId, version: u32 },
    #[error(transparent)]
    Kv(#[from] KvError),
    #[error("reading LDK Node's prepared transaction record for send {id} (version {version})")]
    Prepared {
        id: OnchainSendId,
        version: u32,
        #[source]
        source: NodeError,
    },
}

fn should_emit_bump_failed(
    queued: Queued,
    settled: &OnchainSend,
    user_splice_id: UserSpliceId,
    view: &SendView,
) -> bool {
    queued == Queued::SinceTheStart
        && settled.bump_splices().contains(&user_splice_id)
        && !view.splices.signed_rounds.contains(&user_splice_id)
        && view.direct.prepared != PreparedState::Corrupt
        && matches!(
            settled.shown(view),
            OnchainSendState::Signed(SignedSend {
                state: SignedState::Confirming,
                ..
            })
        )
}

/// Applies a splice or sync event of LDK Node's to the sends it concerns.
///
/// A round the LSP started, to replace the wallet's, carries the wallet's contribution and its
/// `user_splice_id` along, so its [`Event::SpliceNegotiated`] adds a version like any other.
#[expect(
    clippy::too_many_lines,
    reason = "dispatches all splice and sync events to send settlement and activity recording"
)]
async fn record_event<O: SendOracle<Error = SettleError>>(
    kv: &KvStore,
    activity: &ActivityStore,
    event: &Event,
    queued: Queued,
    mut events: Option<&mut Vec<OnchainSendEvent>>,
    oracle: &O,
) -> Result<(), SettleError> {
    match event {
        Event::ChannelReady { .. }
        | Event::OnchainWalletSynced { .. }
        | Event::SpliceTxStatusChanged { .. } => {
            kv.settle_open_sends(activity, None, queued, events, oracle)
                .await
        }
        Event::SpliceNegotiated {
            new_funding_txo,
            user_splice_id,
            ..
        } => {
            let mut handled = None;
            if let Some(user_splice_id) = user_splice_id {
                let txid = new_funding_txo.txid;
                match kv.onchain_send_of(*user_splice_id).await? {
                    Owner::NoneReadable { unreadable } => {
                        if unreadable > 0 {
                            log::error!(
                                "splice {user_splice_id} is signed as {txid} and may be of a send \
                                 whose record cannot be read"
                            );
                        }
                    }
                    Owner::Send(held, send) => {
                        let id = held.id;
                        handled = Some(id);
                        let observe = match events.as_deref_mut() {
                            Some(events) => Observe::Collect(events),
                            None => Observe::Replay,
                        };
                        kv.change_asked_send_with(
                            activity,
                            &held,
                            *send,
                            observe,
                            BroadcastMode::Immediate,
                            &[],
                            oracle,
                            |send, view| {
                                send.with_negotiated_round(id, *user_splice_id, txid, view)
                            },
                        )
                        .await?;
                    }
                }
            }
            kv.settle_open_sends(activity, handled, queued, events, oracle)
                .await
        }
        Event::SpliceNegotiationFailed {
            reason,
            user_splice_id,
            ..
        } => {
            let mut handled = None;
            if let Some(user_splice_id) = user_splice_id {
                match kv.onchain_send_of(*user_splice_id).await? {
                    Owner::NoneReadable { .. } => {}
                    Owner::Send(held, send) => {
                        let id = held.id;
                        handled = Some(id);
                        let ended = Ended {
                            user_splice_id: *user_splice_id,
                            why: reason.as_ref().into(),
                        };
                        if queued == Queued::SinceTheStart
                            && matches!(send.recorded, Recorded::Negotiating)
                        {
                            kv.onchain_sends.accept(*user_splice_id);
                            kv.onchain_sends.report(&held, ended);
                        }
                        let observe = match events.as_deref_mut() {
                            Some(events) => Observe::Collect(events),
                            None => Observe::Replay,
                        };
                        let (settled, view) = kv
                            .settle_held_send(
                                activity,
                                &held,
                                *send,
                                Some(EndedAttempt::Splice(ended)),
                                queued,
                                observe,
                                oracle,
                            )
                            .await?;
                        if let Some(events) = events.as_deref_mut()
                            && should_emit_bump_failed(queued, &settled, *user_splice_id, &view)
                        {
                            events.push(OnchainSendEvent::BumpFailed {
                                id,
                                bump_id: public_bump_id(*user_splice_id),
                                reason: ended.why,
                            });
                        }
                    }
                }
            }
            kv.settle_open_sends(activity, handled, queued, events, oracle)
                .await
        }
        _ => Ok(()),
    }
}

/// Live `SendOracle` backed by an `Arc<Node>`, reading prepared records asynchronously without
/// `spawn_blocking`.
pub(crate) struct NodeOracle(Arc<Node>);

pub(crate) fn node_oracle(node: &Arc<Node>) -> NodeOracle {
    NodeOracle(Arc::clone(node))
}

impl SendOracle for NodeOracle {
    type Error = SettleError;

    async fn ask(&self, id: OnchainSendId, query: SendQuery) -> Result<SendView, SettleError> {
        send_view_on_node_async(&self.0, id, query).await
    }

    async fn broadcast_prepared(
        &self,
        id: OnchainSendId,
        op_id: OnchainOperationId,
    ) -> Result<(), SettleError> {
        let node = Arc::clone(&self.0);
        match Handle::current()
            .spawn_blocking(move || broadcast_prepared_best_effort(&node, id, op_id))
            .await
        {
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

/// Pre-start `SendOracle` backed by `Arc<Node>` with async reads and no-op broadcasts.
struct PreStartNodeOracle(Arc<Node>);

impl SendOracle for PreStartNodeOracle {
    type Error = SettleError;

    async fn ask(&self, id: OnchainSendId, query: SendQuery) -> Result<SendView, SettleError> {
        send_view_on_node_async(&self.0, id, query).await
    }

    fn broadcast_prepared(
        &self,
        _id: OnchainSendId,
        _op_id: OnchainOperationId,
    ) -> impl Future<Output = Result<(), SettleError>> {
        ready(Ok(()))
    }
}

/// Startup `SendOracle` running synchronously on `&Node` under `runtime.block_on` (LDK Node's
/// `Runtime::block_on` uses `block_in_place`, matching `repair_open_invoices`).
struct SyncOracle<A, B> {
    ask: A,
    broadcast: B,
}

impl<A, B> SendOracle for SyncOracle<A, B>
where
    A: Fn(OnchainSendId, SendQuery) -> Result<SendView, SettleError>,
    B: Fn(OnchainSendId, OnchainOperationId) -> Result<(), SettleError>,
{
    type Error = SettleError;

    fn ask(
        &self,
        id: OnchainSendId,
        query: SendQuery,
    ) -> impl Future<Output = Result<SendView, SettleError>> {
        ready((self.ask)(id, query))
    }

    fn broadcast_prepared(
        &self,
        id: OnchainSendId,
        op_id: OnchainOperationId,
    ) -> impl Future<Output = Result<(), SettleError>> {
        ready((self.broadcast)(id, op_id))
    }
}

/// Phase 1 durable handling for an owning on-chain send on `SpliceNegotiated` and
/// `SpliceNegotiationFailed` only. Defers prepared direct broadcasts and fences
/// `kv.onchain_sends.report()` into `EventCommit::release()`.
pub(crate) async fn handle_event_phase1(
    node: &Arc<Node>,
    kv: &KvStore,
    activity: &ActivityStore,
    event: &Event,
    out_events: &mut Vec<OnchainSendEvent>,
    out_broadcasts: &mut Vec<(OnchainSendId, OnchainOperationId)>,
) -> Result<Phase1OnchainOutcome, SettleError> {
    let oracle = node_oracle(node);
    match event {
        Event::SpliceNegotiated {
            new_funding_txo,
            user_splice_id: Some(user_splice_id),
            ..
        } => {
            let txid = new_funding_txo.txid;
            match kv.onchain_send_of(*user_splice_id).await? {
                Owner::NoneReadable { unreadable } => {
                    if unreadable > 0 {
                        log::error!(
                            "splice {user_splice_id} is signed as {txid} and may be of a send \
                             whose record cannot be read"
                        );
                    }
                }
                Owner::Send(held, send) => {
                    let id = held.id;
                    kv.change_asked_send_with(
                        activity,
                        &held,
                        *send,
                        Observe::Collect(out_events),
                        BroadcastMode::Defer(out_broadcasts),
                        &[],
                        &oracle,
                        |send, view| send.with_negotiated_round(id, *user_splice_id, txid, view),
                    )
                    .await?;
                }
            }
            Ok(Phase1OnchainOutcome::default())
        }
        Event::SpliceNegotiationFailed {
            reason,
            user_splice_id: Some(user_splice_id),
            ..
        } => {
            let mut pending_report = None;
            if let Owner::Send(held, send) = kv.onchain_send_of(*user_splice_id).await? {
                let id = held.id;
                let ended = Ended {
                    user_splice_id: *user_splice_id,
                    why: reason.as_ref().into(),
                };
                let (settled, view) = kv
                    .settle_held_send_with(
                        activity,
                        &held,
                        *send,
                        Some(EndedAttempt::Splice(ended)),
                        Queued::SinceTheStart,
                        Observe::Collect(out_events),
                        BroadcastMode::Defer(out_broadcasts),
                        &oracle,
                    )
                    .await?;
                if matches!(settled.recorded, Recorded::Negotiating) {
                    pending_report = Some(PendingSpliceReport { id, ended });
                }
                if should_emit_bump_failed(Queued::SinceTheStart, &settled, *user_splice_id, &view)
                {
                    out_events.push(OnchainSendEvent::BumpFailed {
                        id,
                        bump_id: public_bump_id(*user_splice_id),
                        reason: ended.why,
                    });
                }
            }
            Ok(Phase1OnchainOutcome { pending_report })
        }
        _ => Ok(Phase1OnchainOutcome::default()),
    }
}

/// Phase 2 open-send settling, preserving partial events and deferred broadcasts across errors.
pub(crate) async fn settle_open_sends_phase2(
    node: &Arc<Node>,
    kv: &KvStore,
    activity: &ActivityStore,
    out_events: &mut Vec<OnchainSendEvent>,
    out_broadcasts: &mut Vec<(OnchainSendId, OnchainOperationId)>,
) -> Result<(), SettleError> {
    let oracle = node_oracle(node);
    kv.settle_open_sends_with(
        activity,
        None,
        Queued::SinceTheStart,
        Some(out_events),
        Some(out_broadcasts),
        &oracle,
    )
    .await
}

#[cfg(test)]
async fn handle_event_with<O: SendOracle<Error = SettleError>>(
    kv: &KvStore,
    activity: &ActivityStore,
    event: &Event,
    oracle: &O,
) -> Result<Vec<OnchainSendEvent>, SettleError> {
    let mut events = Vec::new();
    record_event(
        kv,
        activity,
        event,
        Queued::SinceTheStart,
        Some(&mut events),
        oracle,
    )
    .await?;
    Ok(events)
}

/// Applies an event queued before the stop, during exclusive startup replay (spec 04).
pub(crate) async fn replay_event(
    kv: &KvStore,
    activity: &ActivityStore,
    event: &Event,
    ask: impl Fn(OnchainSendId, SendQuery) -> Result<SendView, SettleError>,
) -> Result<(), SettleError> {
    let oracle = SyncOracle {
        ask,
        broadcast: |_, _| Ok(()),
    };
    record_event(kv, activity, event, Queued::BeforeTheStart, None, &oracle).await
}

/// Async pre-start replay for `EventDelivery::PreStart` inside `EventSink::on_event`.
pub(crate) async fn replay_event_async(
    node: &Arc<Node>,
    kv: &KvStore,
    activity: &ActivityStore,
    event: &Event,
) -> Result<(), SettleError> {
    let oracle = PreStartNodeOracle(Arc::clone(node));
    record_event(kv, activity, event, Queued::BeforeTheStart, None, &oracle).await
}

/// Spec 03, Records and restarts: settles every send once the queued events have been replayed and
/// before the node starts, rebroadcasting any confirming direct sends.
pub(crate) async fn repair(
    kv: &KvStore,
    activity: &ActivityStore,
    ask: impl Fn(OnchainSendId, SendQuery) -> Result<SendView, SettleError>,
    broadcast: impl Fn(OnchainSendId, OnchainOperationId) -> Result<(), SettleError>,
) -> Result<(), SettleError> {
    let oracle = SyncOracle { ask, broadcast };
    kv.settle_every_onchain_send(activity, &oracle).await
}

#[cfg(test)]
pub(crate) mod tests {
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use proptest::prelude::*;
    use tender_core::activity::{
        ActivityId, ActivityKind, FINALIZATION_DEPTH, MaxActivityEntries, OnchainSendActivityStatus,
    };
    use tender_ldk_engine::bitcoin::{BlockHash, OutPoint};
    use tender_ldk_engine::lightning::io;
    use tender_ldk_engine::lightning::util::persist::{
        KVStore, KVStoreSync as _, PaginatedKVStore, PaginatedKVStoreSyncWrapper,
        PaginatedListResponse,
    };
    use tender_ldk_engine::lightning_types::string::UntrustedString;
    use tender_ldk_engine::{
        NodeError, SpliceCandidate, SpliceDetails, SpliceOutput, UserChannelId,
    };
    use tokio::runtime::Handle;

    use tender_core::fee_rate::{SatPerKvbTooLow, SatPerVbZero};

    use super::OnchainSendState as Shown;
    use super::*;
    use crate::activity_store::{SettledReconcileResult, SettledReconcileSnapshot};
    use crate::kv::{Memory, SharedStore, kv_failing_reads};
    use crate::slot::SpliceSlot;
    use crate::splice_in::tests::usable_channel;
    use crate::splice_out::tests::{Answer, FakeNode, make};

    pub(crate) const ID: OnchainSendId = OnchainSendId([0xab; 32]);
    const FIRST: UserSpliceId = UserSpliceId(1);
    const SECOND: UserSpliceId = UserSpliceId(2);

    pub(crate) fn block_on<F: Future>(future: F) -> F::Output {
        thread_local! {
            static RUNTIME: tokio::runtime::Runtime =
                tokio::runtime::Builder::new_current_thread()
                    .enable_time()
                    .build()
                    .unwrap();
        }
        RUNTIME.with(|runtime| runtime.block_on(future))
    }

    fn address(text: &str) -> Address {
        text.parse::<Address<NetworkUnchecked>>()
            .unwrap()
            .assume_checked()
    }

    pub(crate) fn request() -> Request {
        Request {
            address: address("bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080"),
            amount: Amount::Exact(Msat(50_000_000).try_into().unwrap()),
            fee: FeeSelection::default(),
        }
    }

    fn named(sat_per_vb: u64, below_estimate: bool) -> NamedRate {
        NamedRate {
            rate: SatPerKvb::new(sat_per_vb * 1_000).unwrap(),
            below_estimate,
        }
    }

    fn attempt(user_splice_id: UserSpliceId) -> Attempt {
        Attempt {
            estimate: FeeRate::from_sat_per_kwu(500),
            kind: AttemptKind::SpliceOut(user_splice_id),
            built: None,
        }
    }

    fn direct_attempt(version: u32) -> Attempt {
        Attempt {
            estimate: FeeRate::from_sat_per_kwu(500),
            kind: AttemptKind::Direct { version },
            built: None,
        }
    }

    pub(crate) const BUILT: Built = Built {
        amount: Sat(50_000),
        fee: Sat(700),
    };

    fn txid(byte: u8) -> Txid {
        Txid::from_byte_array([byte; 32])
    }

    fn version(byte: u8) -> SignedVersion {
        SignedVersion {
            txid: txid(byte),
            cost: Some(Cost {
                fee: Sat(u64::from(byte) * 100),
                rate: FeeRate::from_sat_per_kwu(1_000 * u64::from(byte)),
            }),
        }
    }

    fn versions(bytes: &[u8]) -> Recorded {
        Recorded::Signed(SignedRecord {
            versions: Versions {
                first: version(bytes[0]),
                later: bytes[1..].iter().copied().map(version).collect(),
            },
            bump_splices: Vec::new(),
            pending_direct_bump: None,
            latest_direct_bump: None,
        })
    }

    fn send(recorded: Recorded) -> OnchainSend {
        OnchainSend {
            request: request(),
            attempt: attempt(FIRST),
            next_direct_version: 0,
            replaced: Vec::new(),
            recorded,
        }
    }

    /// `send(recorded)`, with what LDK listed beside the round that signed it.
    fn send_built(recorded: Recorded) -> OnchainSend {
        OnchainSend {
            attempt: Attempt {
                built: Some(BUILT),
                ..attempt(FIRST)
            },
            ..send(recorded)
        }
    }

    pub(crate) fn store() -> (Arc<Memory>, KvStore) {
        let memory = Arc::new(Memory::default());
        let (_, kv) = SharedStore::pair(PaginatedKVStoreSyncWrapper(Arc::clone(&memory)));
        (memory, kv)
    }

    fn put(memory: &Memory, id: OnchainSendId, bytes: Vec<u8>) {
        memory
            .write(PRIMARY, ONCHAIN_PAYMENTS_SECONDARY, &id.to_string(), bytes)
            .unwrap();
    }

    fn raw(memory: &Memory, id: OnchainSendId) -> Vec<u8> {
        memory
            .read(PRIMARY, ONCHAIN_PAYMENTS_SECONDARY, &id.to_string())
            .unwrap()
    }

    pub(crate) fn read(kv: &KvStore, id: OnchainSendId) -> OnchainSend {
        block_on(kv.onchain_send(id)).unwrap().unwrap()
    }

    pub(crate) const ESTIMATE: FeeRate = FeeRate::from_sat_per_kwu(500);

    /// The send in the way of an attempt.
    #[derive(Debug, Eq, PartialEq)]
    enum Existing {
        OtherRequest(Box<OnchainPayment>),
        Underway(Box<OnchainPayment>),
    }

    /// Longer than any test runs.
    pub(crate) fn patience() -> Patience {
        Patience::from_now_for_test(std::time::Duration::from_secs(600))
    }

    /// Records an attempt at `request` that LDK is never asked for, if by `ldk` one may begin.
    async fn begin_by(
        kv: &KvStore,
        ldk: &Ldk,
        id: OnchainSendId,
        request: Request,
        estimate: FeeRate,
    ) -> Result<UserSpliceId, Existing> {
        let starting = SpliceSlot::default().start().await;
        let node = FakeNode::over(ldk.clone());
        let amount = request.amount;
        let to = request.address.clone();
        let cleared = kv.clear_onchain_send(
            ActivityStore::new(kv.clone()),
            starting,
            id,
            request,
            node,
            patience(),
        );
        let cleared = match cleared.await {
            Err(error) => match error.into_reason() {
                OnchainSendReason::OtherRequest { existing } => {
                    return Err(Existing::OtherRequest(existing));
                }
                OnchainSendReason::Underway { existing } => {
                    return Err(Existing::Underway(existing));
                }
                reason => panic!("{reason:?}"),
            },
            Ok(cleared) => cleared,
        };
        let decided = Decided {
            cleared,
            estimate,
            plan: Plan::SpliceOut(SpliceOut {
                target: (&usable_channel()).into(),
                to,
                amount,
                rate: estimate,
            }),
        };
        Ok(decided
            .begin()
            .await
            .unwrap()
            .send
            .current_user_splice_id()
            .unwrap())
    }

    /// Records the first attempt at a send that LDK is never asked for.
    pub(crate) async fn begin_unasked(
        kv: &KvStore,
        id: OnchainSendId,
        request: Request,
        estimate: FeeRate,
    ) -> UserSpliceId {
        begin_by(kv, &Ldk::default(), id, request, estimate)
            .await
            .unwrap()
    }

    fn begin(kv: &KvStore, ldk: &Ldk, request: Request) -> Result<UserSpliceId, Existing> {
        block_on(begin_by(kv, ldk, ID, request, ESTIMATE))
    }

    /// The payment `send` reads as, by `ldk`.
    fn payment(send: &OnchainSend, ldk: &Ldk) -> Box<OnchainPayment> {
        let view = ldk.view(ID, &send.query(ID), ldk.fail_stopped).unwrap();
        Box::new(send.payment(ID, &view))
    }

    /// A candidate of the wallet's splice-out, with the cost [`version`] gives its transaction.
    pub(crate) fn candidate(
        user_splice_id: UserSpliceId,
        status: SpliceCandidateStatus,
    ) -> SpliceCandidate {
        let byte = match &status {
            SpliceCandidateStatus::Negotiated { txid, .. }
            | SpliceCandidateStatus::AwaitingSignatures { txid, .. } => txid.to_byte_array()[0],
            _ => 1,
        };
        let cost = version(byte).cost.unwrap();
        SpliceCandidate {
            contribution: Some(SpliceContribution {
                parameters: SpliceParameters::Out {
                    outputs: vec![SpliceOutput {
                        amount_sats: BUILT.amount.0,
                        script_pubkey: request().address.script_pubkey(),
                    }],
                },
                estimated_fee_sats: cost.fee.0,
                feerate_sat_per_kwu: cost.rate.sat_per_kwu(),
                user_splice_id: Some(user_splice_id),
            }),
            status,
        }
    }

    pub(crate) fn negotiated(byte: u8) -> SpliceCandidateStatus {
        SpliceCandidateStatus::Negotiated {
            txid: txid(byte),
            new_channel_value_satoshis: 40_000,
        }
    }

    pub(crate) fn channel(candidates: Vec<SpliceCandidate>) -> ChannelDetails {
        ChannelDetails {
            splice_details: Some(SpliceDetails {
                candidates,
                confirmed_candidate: None,
                received_splice_locked_txid: None,
            }),
            ..usable_channel()
        }
    }

    pub(crate) fn signed_event(user_splice_id: Option<UserSpliceId>, byte: u8) -> Event {
        let channel = usable_channel();
        Event::SpliceNegotiated {
            channel_id: channel.channel_id,
            user_channel_id: UserChannelId(42),
            counterparty_node_id: channel.counterparty.node_id,
            new_funding_txo: OutPoint::new(txid(byte), 0),
            user_splice_id,
        }
    }

    fn failed_event(user_splice_id: UserSpliceId) -> Event {
        let channel = usable_channel();
        Event::SpliceNegotiationFailed {
            channel_id: channel.channel_id,
            user_channel_id: UserChannelId(42),
            counterparty_node_id: channel.counterparty.node_id,
            reason: Some(SpliceFailureReason::PeerDisconnected),
            parameters: None,
            user_splice_id: Some(user_splice_id),
        }
    }

    /// What LDK and LDK Node say, for a test to set.
    #[derive(Clone, Debug, Default)]
    pub(crate) struct Ldk {
        pub(crate) best_height: u32,
        pub(crate) channels: Vec<ChannelDetails>,
        pub(crate) fail_stopped: bool,
        pub(crate) pending: Vec<UserSpliceId>,
        pub(crate) prepared: HashMap<OnchainOperationId, Result<PreparedState, NodeError>>,
        pub(crate) rounds: Vec<(UserSpliceId, SpliceOutRound)>,
        /// Rounds omitted during `read_splices`'s per-id pass and visible only in its combined query.
        pub(crate) rounds_on_combined_only: Vec<(UserSpliceId, SpliceOutRound)>,
        pub(crate) tx_statuses: HashMap<Txid, OnchainTxStatus>,
    }

    impl Ldk {
        fn listing(channels: &[ChannelDetails]) -> Self {
            Self {
                channels: channels.to_vec(),
                ..Self::default()
            }
        }

        fn with_pending(pending: &[UserSpliceId]) -> Self {
            Self {
                pending: pending.to_vec(),
                ..Self::default()
            }
        }

        /// `rounds`, all of the first attempt.
        fn with_rounds(rounds: &[SpliceOutRound]) -> Self {
            Self {
                rounds: rounds.iter().map(|round| (FIRST, round.clone())).collect(),
                ..Self::default()
            }
        }

        pub(crate) fn splices(&self, asked: &[UserSpliceId]) -> Splices {
            read_splices(
                asked.to_vec(),
                self.best_height,
                &self.channels,
                |splice| self.pending.contains(&splice),
                |ids| {
                    let combined = ids.len() > 1;
                    self.rounds
                        .iter()
                        .chain(
                            combined
                                .then_some(self.rounds_on_combined_only.as_slice())
                                .into_iter()
                                .flatten(),
                        )
                        .filter(|(splice, _)| ids.contains(splice))
                        .map(|(_, round)| round.clone())
                        .collect()
                },
            )
        }

        pub(crate) fn view(
            &self,
            id: OnchainSendId,
            query: &SendQuery,
            fail_stopped: bool,
        ) -> Result<SendView, SettleError> {
            let splices = if query.user_splice_ids.is_empty() {
                Splices::default()
            } else {
                self.splices(&query.user_splice_ids)
            };
            let prepared = match query.direct_op {
                None => PreparedState::Absent,
                Some(op) => match self.prepared.get(&op) {
                    None => PreparedState::Absent,
                    Some(Ok(state)) => *state,
                    Some(Err(source)) => {
                        return Err(SettleError::Prepared {
                            id,
                            version: op.version,
                            source: *source,
                        });
                    }
                },
            };
            let mut tx_statuses = HashMap::new();
            for txid in query
                .stored_txids
                .iter()
                .copied()
                .chain(prepared.found().map(|prepared| prepared.txid))
            {
                if !splices.rounds.iter().any(|round| round.txid == txid)
                    && let Some(status) = self.tx_statuses.get(&txid)
                {
                    tx_statuses.insert(txid, status.clone());
                }
            }
            Ok(SendView {
                direct: DirectView {
                    best_height: self.best_height,
                    fail_stopped,
                    prepared,
                    tx_statuses,
                },
                splices,
                tx_deltas: HashMap::new(),
            })
        }

        fn oracle(&self) -> LdkOracle {
            LdkOracle {
                ldk: self.clone(),
                broadcasts: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    #[derive(Clone)]
    struct LdkOracle {
        ldk: Ldk,
        broadcasts: Arc<Mutex<Vec<OnchainOperationId>>>,
    }

    impl LdkOracle {
        fn broadcasts(&self) -> Vec<OnchainOperationId> {
            self.broadcasts.lock().unwrap().clone()
        }
    }

    impl SendOracle for LdkOracle {
        type Error = SettleError;

        fn ask(
            &self,
            id: OnchainSendId,
            query: SendQuery,
        ) -> impl Future<Output = Result<SendView, SettleError>> {
            ready(self.ldk.view(id, &query, self.ldk.fail_stopped))
        }

        fn broadcast_prepared(
            &self,
            _id: OnchainSendId,
            op_id: OnchainOperationId,
        ) -> impl Future<Output = Result<(), SettleError>> {
            self.broadcasts.lock().unwrap().push(op_id);
            ready(Ok(()))
        }
    }

    fn view_of(splices: Splices) -> SendView {
        SendView {
            direct: DirectView::default(),
            splices,
            tx_deltas: HashMap::new(),
        }
    }

    pub(crate) fn round(byte: u8, state: SpliceOutRoundState) -> SpliceOutRound {
        SpliceOutRound {
            txid: txid(byte),
            status: SpliceTxStatus::Unconfirmed,
            state,
        }
    }

    fn confirmed(byte: u8, confirmations: u32) -> SpliceOutRound {
        SpliceOutRound {
            status: SpliceTxStatus::Confirmed {
                height: 100,
                block_hash: BlockHash::all_zeros(),
                confirmations,
            },
            ..round(byte, SpliceOutRoundState::Signed)
        }
    }

    fn beaten(byte: u8, by: u8, state: SpliceOutRoundState) -> SpliceOutRound {
        SpliceOutRound {
            status: SpliceTxStatus::Conflicted {
                by: txid(by),
                height: 100,
            },
            ..round(byte, state)
        }
    }

    const DEAD: SpliceOutRoundState = SpliceOutRoundState::Dead;
    const SIGNED: SpliceOutRoundState = SpliceOutRoundState::Signed;
    const UNDECIDED: SpliceOutRoundState = SpliceOutRoundState::Undecided;

    /// Every record there is.
    fn records(kv: &KvStore) -> Vec<(OnchainSendId, Vec<u8>)> {
        block_on(async {
            let mut records = Vec::new();
            let mut page = None;
            loop {
                let read = kv.onchain_sends_page(page).await.unwrap();
                for id in read.ids {
                    let key = id.to_string();
                    let bytes = kv.read_optional(PRIMARY, ONCHAIN_PAYMENTS_SECONDARY, &key);
                    records.push((id, bytes.await.unwrap().unwrap()));
                }
                page = read.next;
                if page.is_none() {
                    return records;
                }
            }
        })
    }

    /// The one send whose record `apply` changes.
    fn changed_by(kv: &KvStore, apply: impl FnOnce()) -> Option<OnchainSendId> {
        let before = records(kv);
        apply();
        let mut changed: Vec<_> = records(kv)
            .into_iter()
            .filter(|record| !before.contains(record))
            .map(|(id, _)| id)
            .collect();
        assert!(changed.len() <= 1, "{changed:?}");
        changed.pop()
    }

    /// The running node's `event`, by the way the event loop takes.
    pub(crate) fn hear(
        kv: &KvStore,
        ldk: &Ldk,
        event: &Event,
    ) -> Result<Vec<OnchainSendEvent>, SettleError> {
        let oracle = ldk.oracle();
        let activity = ActivityStore::new(kv.clone());
        block_on(handle_event_with(kv, &activity, event, &oracle))
    }

    fn live(kv: &KvStore, ldk: &Ldk, event: &Event) -> Option<OnchainSendId> {
        changed_by(kv, || {
            hear(kv, ldk, event).unwrap();
        })
    }

    /// An event queued before the start, by the way the start takes.
    fn replayed(kv: &KvStore, ldk: &Ldk, event: &Event) -> Option<OnchainSendId> {
        let activity = ActivityStore::new(kv.clone());
        let replay = replay_event(kv, &activity, event, |id, query| {
            ldk.view(id, &query, ldk.fail_stopped)
        });
        changed_by(kv, || block_on(replay).unwrap())
    }

    fn event(kv: &KvStore, channels: &[ChannelDetails], event: &Event) -> Option<OnchainSendId> {
        live(kv, &Ldk::listing(channels), event)
    }

    fn channel_ready_event() -> Event {
        let channel = usable_channel();
        Event::ChannelReady {
            channel_id: channel.channel_id,
            user_channel_id: UserChannelId(42),
            counterparty_node_id: Some(channel.counterparty.node_id),
            funding_txo: None,
        }
    }

    fn status_event() -> Event {
        Event::SpliceTxStatusChanged { txid: txid(7) }
    }

    pub(crate) fn repair_by(kv: &KvStore, ldk: &Ldk) -> Result<(), SettleError> {
        let activity = ActivityStore::new(kv.clone());
        block_on(repair(
            kv,
            &activity,
            |id, query| ldk.view(id, &query, ldk.fail_stopped),
            |_, _| Ok(()),
        ))
    }

    /// The repair at start, when LDK has nothing pending and LDK Node no round.
    fn repair_idle(kv: &KvStore, channels: &[ChannelDetails]) -> Result<(), SettleError> {
        repair_by(kv, &Ldk::listing(channels))
    }

    fn interrupted() -> Recorded {
        Recorded::Failed(OnchainSendFailure::Interrupted)
    }

    fn uncosted(byte: u8) -> SignedVersion {
        SignedVersion {
            txid: txid(byte),
            cost: None,
        }
    }

    #[test]
    fn the_repair_passes_over_an_undecryptable_send_and_stops_on_other_read_errors() {
        let (memory, healthy) = store();
        put(&memory, ID, encode(&send(Recorded::Negotiating)));

        let kv = kv_failing_reads(
            Arc::clone(&memory),
            ONCHAIN_PAYMENTS_SECONDARY,
            io::ErrorKind::InvalidData,
        );
        assert!(matches!(
            block_on(kv.onchain_send(ID)),
            Err(KvError::CorruptRecord {
                source: RecordDecodeError::UnreadableValue(cause),
                ..
            }) if cause.contains("auth tag mismatch")
        ));
        repair_idle(&kv, &[]).unwrap();
        assert_eq!(read(&healthy, ID).recorded, Recorded::Negotiating);

        let kv = kv_failing_reads(memory, ONCHAIN_PAYMENTS_SECONDARY, io::ErrorKind::Other);
        assert!(matches!(
            repair_idle(&kv, &[]),
            Err(SettleError::Kv(KvError::Io { .. }))
        ));
    }

    #[test]
    fn a_record_has_the_layout_of_spec_04() {
        let address = request().address.to_string();
        let mut head_v4 = vec![ONCHAIN_SEND_RECORD_VERSION, 0, 0, 0, 0, 0, 0, 0, 44];
        head_v4.extend_from_slice(address.as_bytes());
        let mut head_v1 = vec![1, 0, 0, 0, 0, 0, 0, 0, 44];
        head_v1.extend_from_slice(address.as_bytes());
        let mut splice = vec![0, 0, 0, 0, 0, 0, 1, 0xf4, 1];
        splice.extend_from_slice(&[0; 15]);
        splice.push(1);

        let bare = OnchainSend {
            request: Request {
                amount: Amount::All,
                ..request()
            },
            ..send(Recorded::Failed(OnchainSendFailure::Interrupted))
        };
        let expected_v4 = [
            &head_v4[..],
            &[0, 0, 1],
            &splice,
            &[0],
            &0_u32.to_be_bytes(),
            &[0; 8],
            &[1],
            b"interrupted",
        ]
        .concat();
        assert_eq!(encode(&bare), expected_v4);
        // A v1 record on disk decodes cleanly as splice-out with `next_direct_version = 0`.
        let v1_bare = [
            &head_v1[..],
            &[0, 0],
            &splice,
            &[0],
            &[0; 8],
            &[1],
            b"interrupted",
        ]
        .concat();
        assert_eq!(decode(&v1_bare), Ok(bare));
    }

    #[test]
    fn a_signed_record_has_the_v4_layout_and_decodes_v1_to_v3() {
        let address = request().address.to_string();
        let mut head_v4 = vec![ONCHAIN_SEND_RECORD_VERSION, 0, 0, 0, 0, 0, 0, 0, 44];
        head_v4.extend_from_slice(address.as_bytes());
        let mut head_v3 = vec![3, 0, 0, 0, 0, 0, 0, 0, 44];
        head_v3.extend_from_slice(address.as_bytes());
        let mut head_v2 = vec![2, 0, 0, 0, 0, 0, 0, 0, 44];
        head_v2.extend_from_slice(address.as_bytes());
        let mut head_v1 = vec![1, 0, 0, 0, 0, 0, 0, 0, 44];
        head_v1.extend_from_slice(address.as_bytes());
        let mut splice = vec![0, 0, 0, 0, 0, 0, 1, 0xf4, 1];
        splice.extend_from_slice(&[0; 15]);
        splice.push(1);

        let full = OnchainSend {
            request: Request {
                fee: FeeSelection::Custom(named(3, true)),
                ..request()
            },
            next_direct_version: 2,
            replaced: vec![SECOND],
            ..send_built(versions(&[7]))
        };
        let expected = [
            &head_v4[..],
            &[1, 0, 0, 0, 0, 2, 0xfa, 0xf0, 0x80],
            &[1, 0, 0, 0, 0, 0, 0, 0x0b, 0xb8, 1],
            &splice,
            &[1, 0, 0, 0, 0, 0, 0, 0xc3, 0x50],
            &[0, 0, 0, 0, 0, 0, 0x02, 0xbc],
            &2_u32.to_be_bytes(),
            &[0, 0, 0, 0, 0, 0, 0, 1],
            &2_u128.to_be_bytes(),
            &[2, 0, 0, 0, 0, 0, 0, 0, 1],
            &[7; 32],
            &[1, 0, 0, 0, 0, 0, 0, 0x02, 0xbc],
            &[0, 0, 0, 0, 0, 0, 0x1b, 0x58],
            &[0; 8],
            &[0],
            &[0],
        ]
        .concat();
        assert_eq!(encode(&full), expected);
        assert_eq!(decode(&expected), Ok(full.clone()));
        // Version 3 differs only in its named rate, in whole sat/vB.
        let mut v3_full = expected.clone();
        v3_full[..head_v3.len()].copy_from_slice(&head_v3);
        let rate = head_v3.len() + 9;
        v3_full[rate..rate + 9].copy_from_slice(&[1, 0, 0, 0, 0, 0, 0, 0, 3]);
        assert_eq!(decode(&v3_full), Ok(full.clone()));
        let v2_full = [
            &head_v2[..],
            &[1, 0, 0, 0, 0, 2, 0xfa, 0xf0, 0x80],
            &[1, 0, 0, 0, 0, 0, 0, 0, 3, 1],
            &splice,
            &[1, 0, 0, 0, 0, 0, 0, 0xc3, 0x50],
            &[0, 0, 0, 0, 0, 0, 0x02, 0xbc],
            &2_u32.to_be_bytes(),
            &[0, 0, 0, 0, 0, 0, 0, 1],
            &2_u128.to_be_bytes(),
            &[2, 0, 0, 0, 0, 0, 0, 0, 1],
            &[7; 32],
            &[1, 0, 0, 0, 0, 0, 0, 0x02, 0xbc],
            &[0, 0, 0, 0, 0, 0, 0x1b, 0x58],
        ]
        .concat();
        assert_eq!(decode(&v2_full), Ok(full.clone()));
        let v1_full = [
            &head_v1[..],
            &[1, 0, 0, 0, 0, 2, 0xfa, 0xf0, 0x80],
            &[1, 0, 0, 0, 0, 0, 0, 0, 3, 1],
            &splice,
            &[1, 0, 0, 0, 0, 0, 0, 0xc3, 0x50],
            &[0, 0, 0, 0, 0, 0, 0x02, 0xbc],
            &[0, 0, 0, 0, 0, 0, 0, 1],
            &2_u128.to_be_bytes(),
            &[2, 0, 0, 0, 0, 0, 0, 0, 1],
            &[7; 32],
            &[1, 0, 0, 0, 0, 0, 0, 0x02, 0xbc],
            &[0, 0, 0, 0, 0, 0, 0x1b, 0x58],
        ]
        .concat();
        assert_eq!(
            decode(&v1_full),
            Ok(OnchainSend {
                next_direct_version: 0,
                ..full
            })
        );
    }

    #[test]
    fn a_direct_record_has_the_layout_of_spec_04() {
        let address = request().address.to_string();
        let mut head_v4 = vec![ONCHAIN_SEND_RECORD_VERSION, 0, 0, 0, 0, 0, 0, 0, 44];
        head_v4.extend_from_slice(address.as_bytes());
        let direct = OnchainSend {
            request: Request {
                amount: Amount::All,
                ..request()
            },
            attempt: direct_attempt(0),
            next_direct_version: 1,
            replaced: Vec::new(),
            recorded: Recorded::Negotiating,
        };
        let expected_direct = [
            &head_v4[..],
            &[0, 0, 1],
            &[0, 0, 0, 0, 0, 0, 1, 0xf4, 2],
            &0_u32.to_be_bytes(),
            &[0],
            &1_u32.to_be_bytes(),
            &[0; 8],
            &[0],
        ]
        .concat();
        assert_eq!(encode(&direct), expected_direct);
        assert_eq!(decode(&expected_direct), Ok(direct));
    }

    #[test]
    fn a_record_with_a_value_no_send_has_is_undecodable() {
        // Offsets in the v4 record of 'all' at the medium priority, after the version, the length
        // and the address of 44 characters.
        const AMOUNT: usize = 53;
        const FEE_RATE: usize = AMOUNT + 1;
        const PRIORITY: usize = FEE_RATE + 1;
        const ESTIMATE: usize = PRIORITY + 1;
        const ATTEMPT: usize = ESTIMATE + 8;
        const BUILT: usize = ATTEMPT + 17;
        const NEXT_DIRECT: usize = BUILT + 1;
        const STATE: usize = NEXT_DIRECT + 4 + 8;
        let all = OnchainSend {
            request: Request {
                amount: Amount::All,
                ..request()
            },
            ..send(Recorded::Negotiating)
        };
        let good = encode(&all);
        assert_eq!(good.len(), STATE + 1);
        let bad_tag = |at: usize, tag| {
            let mut bytes = good.clone();
            bytes[at] = tag;
            decode(&bytes)
        };
        for (at, tag, field) in [
            (AMOUNT, 2, OnchainSendTag::Amount),
            (FEE_RATE, 2, OnchainSendTag::FeeRate),
            (PRIORITY, 3, OnchainSendTag::FeePriority),
            (ATTEMPT, 0, OnchainSendTag::Attempt),
            (ATTEMPT, 3, OnchainSendTag::Attempt),
            (BUILT, 2, OnchainSendTag::Built),
            (STATE, 3, OnchainSendTag::State),
        ] {
            assert_eq!(
                bad_tag(at, tag),
                Err(RecordDecodeError::InvalidOnchainSendTag { field, tag })
            );
        }
        for found in [0, ONCHAIN_SEND_RECORD_VERSION + 1] {
            assert_eq!(
                bad_tag(0, found),
                Err(RecordDecodeError::UnsupportedVersion {
                    found,
                    known: ONCHAIN_SEND_RECORD_VERSION,
                })
            );
        }
        let mut below = good.clone();
        below[ESTIMATE..ESTIMATE + 8].copy_from_slice(&24_u64.to_be_bytes());
        assert_eq!(
            decode(&below),
            Err(RecordDecodeError::FeeRateBelowOnchainFloor { sat_per_kwu: 24 })
        );
        assert!(matches!(
            bad_tag(9, b'x'),
            Err(RecordDecodeError::InvalidAddress(_))
        ));
        assert_eq!(bad_tag(9, 0xff), Err(RecordDecodeError::NotUtf8));

        let with =
            |at: usize, inserted: &[u8]| decode(&[&good[..at], inserted, &good[at + 1..]].concat());
        assert!(matches!(
            with(AMOUNT, &[1, 0, 0, 0, 0, 0, 0, 0, 1]),
            Err(RecordDecodeError::InvalidAmount(_))
        ));
        assert_eq!(
            with(STATE, &[2, 0, 0, 0, 0, 0, 0, 0, 0]),
            Err(RecordDecodeError::NoSignedVersion)
        );
        assert!(matches!(
            with(STATE, b"\x01no_such_reason"),
            Err(RecordDecodeError::UnknownOnchainSendFailure(_))
        ));
        assert_eq!(decode(&[]), Err(RecordDecodeError::Empty));
        assert_eq!(
            decode(&[&good[..], &[9]].concat()),
            Err(RecordDecodeError::TrailingBytes { count: 1 })
        );
    }

    #[test]
    fn a_named_rate_below_the_minimum_of_its_versions_unit_is_undecodable() {
        let all = OnchainSend {
            request: Request {
                amount: Amount::All,
                ..request()
            },
            ..send(Recorded::Negotiating)
        };
        let good = encode(&all);
        // The flag and priority of 'all' follow the version, the address and the amount; a named
        // rate replaces both.
        let fee = 1 + 8 + 44 + 1;
        let named_rate = |version: u8, inserted: &[u8]| {
            let mut bytes = [&good[..fee], inserted, &good[fee + 2..]].concat();
            bytes[0] = version;
            decode(&bytes)
        };
        assert_eq!(
            named_rate(4, &[1, 0, 0, 0, 0, 0, 0, 0, 99, 0]),
            Err(RecordDecodeError::InvalidFeeRate(
                NamedRateTooLow::SatPerKvb(SatPerKvbTooLow)
            ))
        );
        assert_eq!(
            named_rate(3, &[1, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
            Err(RecordDecodeError::InvalidFeeRate(
                NamedRateTooLow::SatPerVb(SatPerVbZero)
            ))
        );
        assert_eq!(
            named_rate(4, &[1, 0, 0, 0, 0, 0, 0, 0, 100, 2]),
            Err(RecordDecodeError::InvalidOnchainSendTag {
                field: OnchainSendTag::BelowEstimate,
                tag: 2
            })
        );
    }

    #[test]
    fn a_v2_record_refuses_invalid_direct_version_and_v1_refuses_direct_tag() {
        const ATTEMPT: usize = 53 + 1 + 1 + 1 + 8;
        let all = OnchainSend {
            request: Request {
                amount: Amount::All,
                ..request()
            },
            ..send(Recorded::Negotiating)
        };
        let mut v1_direct = encode(&all);
        v1_direct[0] = 1;
        // Version 1 holds no priority byte.
        v1_direct.remove(53 + 1 + 1);
        v1_direct[ATTEMPT - 1] = DIRECT;
        assert_eq!(
            decode(&v1_direct),
            Err(RecordDecodeError::InvalidOnchainSendTag {
                field: OnchainSendTag::Attempt,
                tag: DIRECT,
            })
        );
        let mut invalid_direct = encode(&OnchainSend {
            attempt: direct_attempt(2),
            next_direct_version: 3,
            ..all
        });
        let direct_next_offset = ATTEMPT + 5 + 1;
        for next in [0_u32, 1, 2] {
            invalid_direct[direct_next_offset..direct_next_offset + 4]
                .copy_from_slice(&next.to_be_bytes());
            assert_eq!(
                decode(&invalid_direct),
                Err(RecordDecodeError::InvalidDirectVersion { next, version: 2 })
            );
        }
        for recorded in [Recorded::Negotiating, interrupted()] {
            let built_unsigned = encode(&OnchainSend {
                attempt: Attempt {
                    built: Some(BUILT),
                    ..direct_attempt(0)
                },
                next_direct_version: 1,
                recorded,
                ..send(Recorded::Negotiating)
            });
            assert_eq!(
                decode(&built_unsigned),
                Err(RecordDecodeError::DirectBuiltWithoutSigned)
            );
        }
    }

    #[test]
    fn a_failure_is_recorded_by_ldks_reason() {
        let text = || UntrustedString("why".to_string());
        for (reason, failure) in [
            (None, OnchainSendFailure::Unknown),
            (
                Some(SpliceFailureReason::CannotInitiateRbf),
                OnchainSendFailure::CannotInitiateRbf,
            ),
            (
                Some(SpliceFailureReason::ChannelClosing),
                OnchainSendFailure::ChannelClosing,
            ),
            (
                Some(SpliceFailureReason::ContributionInvalid),
                OnchainSendFailure::ContributionInvalid,
            ),
            (
                Some(SpliceFailureReason::CounterpartyAborted { msg: text() }),
                OnchainSendFailure::CounterpartyAborted,
            ),
            (
                Some(SpliceFailureReason::FeeRateTooLow),
                OnchainSendFailure::FeeRateTooLow,
            ),
            (
                Some(SpliceFailureReason::LocallyCanceled),
                OnchainSendFailure::LocallyCanceled,
            ),
            (
                Some(SpliceFailureReason::NegotiationError {
                    msg: "why".to_string(),
                }),
                OnchainSendFailure::NegotiationError,
            ),
            (
                Some(SpliceFailureReason::PeerDisconnected),
                OnchainSendFailure::PeerDisconnected,
            ),
            (
                Some(SpliceFailureReason::Unknown),
                OnchainSendFailure::Unknown,
            ),
        ] {
            assert_eq!(OnchainSendFailure::from(reason.as_ref()), failure);
        }
        for failure in OnchainSendFailure::EVERY {
            assert_eq!(failure.code().parse(), Ok(failure));
        }
    }

    #[test]
    fn a_v4_record_round_trips_each_priority_and_a_named_rate_of_100_sat_per_kvb() {
        let least = FeeSelection::Custom(NamedRate {
            rate: SatPerKvb::MIN,
            below_estimate: true,
        });
        for fee in [
            least,
            FeeSelection::Priority(FeePriority::High),
            FeeSelection::Priority(FeePriority::Low),
            FeeSelection::Priority(FeePriority::Medium),
        ] {
            let send = OnchainSend {
                request: Request { fee, ..request() },
                attempt: Attempt {
                    estimate: FeeRate::from_sat_per_kwu(25),
                    ..attempt(FIRST)
                },
                ..send(Recorded::Negotiating)
            };
            assert_eq!(decode(&encode(&send)), Ok(send), "{fee:?}");
        }
    }

    #[test]
    fn a_v3_record_at_ldks_floor_reads_as_1_012_sat_per_vb() {
        let unnamed = OnchainSend {
            attempt: Attempt {
                estimate: FeeRate::from_sat_per_kwu(253),
                ..attempt(FIRST)
            },
            ..send(Recorded::Negotiating)
        };
        // The request's flag is followed by no priority before version 4.
        let mut v3 = encode(&unnamed);
        v3[0] = 3;
        let fee = 1 + 8 + 44 + 9;
        assert_eq!(v3.remove(fee + 1), 1);
        let read = decode(&v3).unwrap();
        assert_eq!(read, unnamed);
        assert_eq!(read.rate().to_string(), "1.012 sat/vB");

        // A named 1 sat/vB was bid at 253 sat/kWu: the request keeps the name, the cost the bid.
        let named_one = OnchainSend {
            request: Request {
                fee: FeeSelection::Custom(named(1, false)),
                ..request()
            },
            ..unnamed
        };
        assert_eq!(named_one.rate().to_string(), "1 sat/vB");
        assert_eq!(
            named_one.attempt.estimate.sat_per_kvb().to_string(),
            "1.012 sat/vB"
        );
    }

    #[test]
    fn a_retry_at_another_priority_is_another_request() {
        let (memory, kv) = store();
        let low = OnchainSend {
            request: Request {
                fee: FeeSelection::Priority(FeePriority::Low),
                ..request()
            },
            ..send(Recorded::Negotiating)
        };
        put(&memory, ID, encode(&low));
        let ldk = Ldk::with_pending(&[FIRST]);
        assert_eq!(
            begin(&kv, &ldk, request()).unwrap_err(),
            Existing::OtherRequest(payment(&low, &ldk))
        );
        assert_eq!(read(&kv, ID), low);
    }

    #[test]
    fn an_attempt_bids_the_named_rate_and_otherwise_the_estimate() {
        let estimate = send(Recorded::Negotiating);
        assert_eq!(
            estimate.rate(),
            ResolvedRate::Estimate(FeeRate::from_sat_per_kwu(500))
        );
        let named_rate = OnchainSend {
            request: Request {
                fee: FeeSelection::Custom(named(1, true)),
                ..request()
            },
            ..estimate
        };
        assert_eq!(
            named_rate.rate(),
            ResolvedRate::Named(SatPerKvb::new(1_000).unwrap())
        );
    }

    #[test]
    fn a_new_id_records_its_request_before_anything_is_signed() {
        let (memory, kv) = store();
        assert_eq!(block_on(kv.onchain_send(ID)).unwrap(), None);
        let recorded = OnchainSend {
            attempt: attempt(begin(&kv, &Ldk::default(), request()).unwrap()),
            ..send(Recorded::Negotiating)
        };
        assert_eq!(read(&kv, ID), recorded);
        assert_eq!(raw(&memory, ID), encode(&recorded));
    }

    #[test]
    fn a_retry_of_a_send_that_is_negotiating_or_signed_records_no_attempt() {
        for recorded in [Recorded::Negotiating, versions(&[7])] {
            let (memory, kv) = store();
            let known = send(recorded);
            put(&memory, ID, encode(&known));
            let ldk = Ldk::with_pending(&[FIRST]);
            assert_eq!(
                begin(&kv, &ldk, request()).unwrap_err(),
                Existing::Underway(payment(&known, &ldk))
            );
            assert_eq!(read(&kv, ID), known);
        }
    }

    #[test]
    fn a_request_repeated_after_its_attempt_was_lost_settles_it_and_begins_another() {
        let (_, kv) = store();
        let nothing = Ldk::default();
        let lost = begin(&kv, &nothing, request()).unwrap();
        let next = begin(&kv, &nothing, request()).unwrap();
        let expected = OnchainSend {
            attempt: attempt(next),
            replaced: vec![lost],
            ..send(Recorded::Negotiating)
        };
        assert_eq!(read(&kv, ID), expected);

        let other = Request {
            fee: FeeSelection::Custom(named(2, false)),
            ..request()
        };
        assert!(matches!(
            begin(&kv, &nothing, other),
            Err(Existing::OtherRequest(_))
        ));
        assert_eq!(
            read(&kv, ID),
            OnchainSend {
                recorded: interrupted(),
                ..expected
            }
        );
    }

    #[test]
    fn an_id_taken_by_another_request_is_told_apart_and_left_alone() {
        let exact = |msat| Amount::Exact(Msat(msat).try_into().unwrap());
        let others = [
            Request {
                address: address("bcrt1q6z64a43mjgkcq0ul2znwneq3spghrlau9slefp"),
                ..request()
            },
            Request {
                amount: Amount::All,
                ..request()
            },
            Request {
                amount: exact(50_001_000),
                ..request()
            },
            Request {
                fee: FeeSelection::Custom(named(2, false)),
                ..request()
            },
            Request {
                fee: FeeSelection::Custom(named(2, true)),
                ..request()
            },
        ];
        for recorded in [
            Recorded::Failed(OnchainSendFailure::PeerDisconnected),
            Recorded::Negotiating,
            versions(&[7]),
        ] {
            for (at, first) in others.iter().enumerate() {
                let known = OnchainSend {
                    request: first.clone(),
                    ..send(recorded.clone())
                };
                for other in others[at + 1..].iter().chain([&request()]) {
                    let (memory, kv) = store();
                    put(&memory, ID, encode(&known));
                    let ldk = Ldk::with_pending(&[FIRST]);
                    assert_eq!(
                        begin(&kv, &ldk, other.clone()).unwrap_err(),
                        Existing::OtherRequest(payment(&known, &ldk))
                    );
                    assert_eq!(read(&kv, ID), known);
                }
            }
        }
    }

    #[test]
    fn a_late_bump_failure_does_not_resurrect_a_folded_send() {
        let (_, kv) = store();
        let activity = ActivityStore::new(kv.clone());
        let Recorded::Signed(mut signed) = versions(&[7]) else {
            unreachable!("versions builds a signed record")
        };
        signed.bump_splices = vec![SECOND];
        let sent = send_built(Recorded::Signed(signed));
        let ldk = Ldk::with_rounds(&[confirmed(7, FINALIZATION_DEPTH)]);
        let query = sent.query(ID);
        let view = ldk.view(ID, &query, false).unwrap();
        let snapshot = |secs: u64, balance: Msat| SettledReconcileSnapshot {
            balance_uncounted: false,
            has_blocking_pending_part: false,
            has_negotiating_onchain_send: false,
            has_pending_outbound_htlcs: false,
            lightning_synced_secs: Some(secs),
            now_secs: secs,
            onchain_synced_secs: Some(secs),
            settled_balance: balance,
            wallet_started_at_secs: 50,
        };
        let row = ActivityId::OnchainSend(ID);
        let balance = Msat(100_000_000);

        block_on(async {
            activity
                .spawn_index_scan(&Handle::current())
                .await
                .unwrap()
                .unwrap();
            let held = kv.onchain_sends.lock(ID).await;
            kv.write_onchain_send(&held, &sent).await.unwrap();
            drop(held);
            activity::record_onchain_send(
                &activity,
                ID,
                &sent,
                &view,
                OnchainSendWriteMode::Upsert,
                OnchainSendFinalization::Allow,
                10,
            )
            .await
            .unwrap();
            for byte in 0..50_u8 {
                activity::record_ln_receive(
                    &activity,
                    PaymentId([100 + byte; 32]),
                    PaymentHash([150 + byte; 32]),
                    1_000,
                    Msat(0),
                    true,
                    20 + u64::from(byte),
                )
                .await
                .unwrap();
            }
            activity
                .run_checkpoint_step(MaxActivityEntries::new(50).unwrap(), 100)
                .await
                .unwrap();
            assert_eq!(activity.read_entry(row).await.unwrap(), None);
            let mut candidate = None;
            for secs in [110, 111] {
                activity
                    .reconcile_settled_snapshot(snapshot(secs, balance), &mut candidate)
                    .await
                    .unwrap();
            }

            handle_event_with(&kv, &activity, &failed_event(SECOND), &ldk.oracle())
                .await
                .unwrap();

            assert_eq!(activity.read_entry(row).await.unwrap(), None);
            assert_eq!(
                activity
                    .reconcile_settled_snapshot(snapshot(112, balance), &mut candidate)
                    .await
                    .unwrap(),
                SettledReconcileResult::Balanced
            );
        });
    }

    #[test]
    fn an_open_splice_send_six_deep_finalizes_only_once_it_leaves_the_open_set() {
        let (_, kv) = store();
        let activity = ActivityStore::new(kv.clone());
        let mut sent = send_built(versions(&[7]));
        if let Recorded::Signed(signed) = &mut sent.recorded {
            signed.bump_splices = vec![SECOND];
        }
        let ldk = Ldk::with_rounds(&[confirmed(7, FINALIZATION_DEPTH)]);
        let row = ActivityId::OnchainSend(ID);
        let balance = Msat(100_000_000);
        let snapshot = |secs: u64| SettledReconcileSnapshot {
            balance_uncounted: false,
            has_blocking_pending_part: false,
            has_negotiating_onchain_send: false,
            has_pending_outbound_htlcs: false,
            lightning_synced_secs: Some(secs),
            now_secs: secs,
            onchain_synced_secs: Some(secs),
            settled_balance: balance,
            wallet_started_at_secs: 50,
        };
        let fill_and_checkpoint = async |first: u8| {
            for byte in first..first + 50 {
                activity::record_ln_receive(
                    &activity,
                    PaymentId([byte; 32]),
                    PaymentHash([byte; 32]),
                    1_000,
                    Msat(0),
                    true,
                    u64::MAX - 500 + u64::from(byte),
                )
                .await
                .unwrap();
            }
            activity
                .run_checkpoint_step(MaxActivityEntries::new(50).unwrap(), 100)
                .await
                .unwrap();
        };

        block_on(async {
            activity
                .spawn_index_scan(&Handle::current())
                .await
                .unwrap()
                .unwrap();
            let held = kv.onchain_sends.lock(ID).await;
            kv.write_onchain_send(&held, &sent).await.unwrap();
            kv.onchain_sends.set_open(&held, true);
            drop(held);

            kv.settle_onchain_send(
                &activity,
                ID,
                Queued::SinceTheStart,
                Observe::OutsideLoop,
                &ldk.oracle(),
            )
            .await
            .unwrap();
            assert_eq!(kv.onchain_sends.open(), [ID]);
            assert!(!activity.read_entry(row).await.unwrap().unwrap().finalized);
            fill_and_checkpoint(100).await;
            assert!(activity.read_entry(row).await.unwrap().is_some());

            let mut events = Vec::new();
            kv.settle_onchain_send(
                &activity,
                ID,
                Queued::SinceTheStart,
                Observe::Collect(&mut events),
                &ldk.oracle(),
            )
            .await
            .unwrap();
            assert_eq!(kv.onchain_sends.open(), []);
            assert!(activity.read_entry(row).await.unwrap().unwrap().finalized);
            fill_and_checkpoint(160).await;
            assert_eq!(activity.read_entry(row).await.unwrap(), None);

            let mut candidate = None;
            for secs in [110, 111] {
                activity
                    .reconcile_settled_snapshot(snapshot(secs), &mut candidate)
                    .await
                    .unwrap();
            }
            handle_event_with(&kv, &activity, &failed_event(SECOND), &ldk.oracle())
                .await
                .unwrap();
            assert_eq!(activity.read_entry(row).await.unwrap(), None);
            assert_eq!(
                activity
                    .reconcile_settled_snapshot(snapshot(112), &mut candidate)
                    .await
                    .unwrap(),
                SettledReconcileResult::Balanced
            );
        });
    }

    #[test]
    fn a_send_whose_crash_lost_its_activity_row_gets_one_at_start() {
        for (ldk, status) in [
            (
                Ldk::with_pending(&[FIRST]),
                OnchainSendActivityStatus::Negotiating,
            ),
            (Ldk::default(), OnchainSendActivityStatus::Failed),
        ] {
            let (memory, kv) = store();
            put(&memory, ID, encode(&send(Recorded::Negotiating)));

            repair_by(&kv, &ldk).unwrap();

            let activity = ActivityStore::new(kv.clone());
            let entry = block_on(activity.read_entry(ActivityId::OnchainSend(ID)))
                .unwrap()
                .expect("the repair writes the missing row");
            assert!(
                matches!(
                    entry.kind,
                    ActivityKind::OnchainSend { status: found, .. } if found == status
                ),
                "{entry:?}"
            );
        }
    }

    /// A send tried three times, the third being negotiated.
    fn retried() -> OnchainSend {
        OnchainSend {
            attempt: attempt(UserSpliceId(3)),
            replaced: vec![FIRST, SECOND],
            ..send(Recorded::Negotiating)
        }
    }

    #[test]
    fn a_retry_of_a_failed_send_replaces_its_attempt_and_keeps_the_ids_before_it() {
        let (_, kv) = store();
        let mut ids = Vec::new();
        for estimate in [500, 900, 700].map(FeeRate::from_sat_per_kwu) {
            let user_splice_id = block_on(begin_unasked(&kv, ID, request(), estimate));
            assert!(!ids.contains(&user_splice_id));
            assert_eq!(
                read(&kv, ID),
                OnchainSend {
                    attempt: Attempt {
                        estimate,
                        ..attempt(user_splice_id)
                    },
                    replaced: ids.clone(),
                    ..send(Recorded::Negotiating)
                }
            );
            ids.push(user_splice_id);
        }
    }

    #[test]
    fn a_replaced_attempts_failure_leaves_a_live_attempt_alone_and_ends_a_lost_one() {
        let current = UserSpliceId(3);
        let live_ones = [
            Ldk::with_pending(&[current]),
            // LDK has yet to drop the replaced attempt's report from its queue.
            Ldk::with_pending(&[current, FIRST, SECOND]),
            Ldk {
                rounds: vec![(current, round(7, UNDECIDED))],
                ..Ldk::default()
            },
        ];
        for ldk in live_ones {
            let (memory, kv) = store();
            put(&memory, ID, encode(&retried()));
            for replaced in [FIRST, SECOND, FIRST] {
                assert_eq!(live(&kv, &ldk, &failed_event(replaced)), None);
            }
            assert_eq!(read(&kv, ID), retried());
        }

        let (memory, kv) = store();
        put(&memory, ID, encode(&retried()));
        let lost = Ldk::with_pending(&[FIRST]);
        assert_eq!(live(&kv, &lost, &failed_event(FIRST)), Some(ID));
        let ended = OnchainSend {
            recorded: interrupted(),
            ..retried()
        };
        assert_eq!(read(&kv, ID), ended);
        assert_eq!(live(&kv, &lost, &failed_event(FIRST)), None);
        assert_eq!(read(&kv, ID), ended);
    }

    #[test]
    fn a_late_signature_of_a_replaced_attempt_is_a_version_and_ends_the_retries() {
        let failed = Recorded::Failed(OnchainSendFailure::PeerDisconnected);
        for (recorded, signed) in [
            (Recorded::Negotiating, versions(&[7])),
            (failed, versions(&[7])),
            (versions(&[9]), versions(&[9, 7])),
        ] {
            let (memory, kv) = store();
            let known = OnchainSend {
                recorded,
                ..retried()
            };
            put(&memory, ID, encode(&known));
            let channels = [channel(vec![candidate(FIRST, negotiated(7))])];
            let late = signed_event(Some(FIRST), 7);
            assert_eq!(event(&kv, &channels, &late), Some(ID));
            // What LDK built for the first attempt is not taken for the third's.
            let after = OnchainSend {
                recorded: signed,
                ..retried()
            };
            assert_eq!(read(&kv, ID), after);
            let ldk = Ldk::default();
            assert_eq!(
                begin(&kv, &ldk, request()).unwrap_err(),
                Existing::Underway(payment(&after, &ldk))
            );
            assert_eq!(event(&kv, &[], &failed_event(UserSpliceId(3))), None);
            assert_eq!(read(&kv, ID), after);
        }
    }

    #[test]
    fn what_ldk_built_is_recorded_once_and_for_its_attempt_alone() {
        let contribution = candidate(FIRST, negotiated(7)).contribution.unwrap();
        assert_eq!(built(&contribution), Some(BUILT));
        let sent = send(Recorded::Negotiating);
        assert_eq!(sent.clone().with_built(SECOND, BUILT), None);
        let first = sent.with_built(FIRST, BUILT).unwrap();
        assert_eq!(first, send_built(Recorded::Negotiating));
        let later = Built {
            fee: Sat(900),
            ..BUILT
        };
        assert_eq!(first.with_built(FIRST, later), None);
    }

    #[test]
    fn payment_built_amount_comes_from_attempt_or_newest_listed_splice() {
        let round_with = |user_splice_id, byte, amount_sats| Round {
            user_splice_id: Some(user_splice_id),
            version: version(byte),
            built: Some(Built {
                amount: Sat(amount_sats),
                fee: Sat(700),
            }),
        };
        let unbuilt = send(Recorded::Negotiating);
        assert_eq!(unbuilt.payment(ID, &SendView::default()).built_amount, None);

        let with_built = unbuilt.clone().with_built(FIRST, BUILT).unwrap();
        let older_listed = view_of(Splices {
            listed: vec![round_with(FIRST, 7, 42_000)],
            ..Splices::default()
        });
        assert_eq!(
            with_built.payment(ID, &SendView::default()).built_amount,
            Some(BUILT.amount)
        );
        assert_eq!(
            with_built.payment(ID, &older_listed).built_amount,
            Some(BUILT.amount)
        );

        let retried_unbuilt = OnchainSend {
            attempt: Attempt {
                built: None,
                ..retried().attempt
            },
            ..retried()
        };
        let both_listed = view_of(Splices {
            listed: vec![
                round_with(FIRST, 7, 41_000),
                round_with(SECOND, 8, 42_000),
                round_with(retried_unbuilt.current_user_splice_id().unwrap(), 9, 43_000),
            ],
            ..Splices::default()
        });
        assert_eq!(
            retried_unbuilt.payment(ID, &both_listed).built_amount,
            Some(Sat(43_000))
        );

        let only_replaced_listed = view_of(Splices {
            listed: vec![round_with(FIRST, 7, 41_000), round_with(SECOND, 8, 42_000)],
            ..Splices::default()
        });
        assert_eq!(
            retried_unbuilt
                .payment(ID, &only_replaced_listed)
                .built_amount,
            Some(Sat(42_000))
        );

        let replaced_signed_late = OnchainSend {
            attempt: Attempt {
                built: Some(BUILT),
                ..retried().attempt
            },
            recorded: versions(&[7]),
            ..retried()
        };
        let replaced_listed = view_of(Splices {
            listed: vec![round_with(FIRST, 7, 41_000)],
            rounds: vec![round(7, SIGNED)],
            ..Splices::default()
        });
        assert_eq!(
            replaced_signed_late
                .payment(ID, &replaced_listed)
                .built_amount,
            Some(Sat(41_000))
        );
    }

    #[test]
    fn a_round_the_lsp_started_is_added_to_the_versions_of_the_send_it_carries() {
        let (memory, kv) = store();
        put(&memory, ID, encode(&send(Recorded::Negotiating)));
        let mut channels = [channel(vec![candidate(FIRST, negotiated(7))])];
        assert_eq!(
            event(&kv, &channels, &signed_event(Some(FIRST), 7)),
            Some(ID)
        );
        assert_eq!(read(&kv, ID), send_built(versions(&[7])));

        // LDK carries the wallet's contribution into the LSP's round, its id with it.
        channels[0] = channel(vec![
            candidate(FIRST, negotiated(7)),
            candidate(FIRST, negotiated(9)),
        ]);
        assert_eq!(
            event(&kv, &channels, &signed_event(Some(FIRST), 9)),
            Some(ID)
        );
        assert_eq!(read(&kv, ID), send_built(versions(&[7, 9])));

        // LDK Node repeats an event until it is acknowledged.
        for byte in [9, 7] {
            assert_eq!(
                event(&kv, &channels, &signed_event(Some(FIRST), byte)),
                None
            );
        }
        assert_eq!(read(&kv, ID), send_built(versions(&[7, 9])));
    }

    #[test]
    fn a_signed_round_ldk_no_longer_lists_is_recorded_without_its_cost() {
        let (memory, kv) = store();
        put(&memory, ID, encode(&send(versions(&[7]))));
        assert_eq!(event(&kv, &[], &signed_event(Some(FIRST), 9)), Some(ID));
        let Recorded::Signed(recorded) = read(&kv, ID).recorded else {
            panic!("the send is signed");
        };
        assert_eq!(
            recorded.versions.iter().copied().collect::<Vec<_>>(),
            [version(7), uncosted(9)]
        );
    }

    #[test]
    fn a_missing_cost_is_filled_in_once_ldk_lists_the_round_and_then_kept() {
        let known = send(Recorded::Signed(SignedRecord {
            versions: Versions {
                first: uncosted(7),
                later: vec![uncosted(9)],
            },
            bump_splices: Vec::new(),
            pending_direct_bump: None,
            latest_direct_bump: None,
        }));
        let channels = [channel(vec![
            candidate(FIRST, negotiated(7)),
            candidate(FIRST, negotiated(9)),
        ])];
        let (memory, kv) = store();
        put(&memory, ID, encode(&known));
        let one_confirmed = Ldk {
            rounds: vec![(FIRST, confirmed(9, 1))],
            ..Ldk::listing(&channels)
        };
        repair_by(&kv, &one_confirmed).unwrap();
        let Recorded::Signed(recorded) = read(&kv, ID).recorded else {
            panic!("the send is signed");
        };
        assert_eq!(
            recorded.versions.iter().copied().collect::<Vec<_>>(),
            [uncosted(7), version(9)]
        );

        put(&memory, ID, encode(&known));
        for byte in [9, 7] {
            let signed = signed_event(Some(FIRST), byte);
            assert_eq!(event(&kv, &[], &signed), None);
            assert_eq!(event(&kv, &channels, &signed), Some(ID));
            assert_eq!(event(&kv, &channels, &signed), None);
        }
        assert_eq!(read(&kv, ID).recorded, versions(&[7, 9]));

        let mut dearer = candidate(FIRST, negotiated(7));
        dearer.contribution.as_mut().unwrap().estimated_fee_sats += 1;
        let channels = [channel(vec![dearer])];
        assert_eq!(event(&kv, &channels, &signed_event(Some(FIRST), 7)), None);
        assert_eq!(read(&kv, ID).recorded, versions(&[7, 9]));
    }

    #[test]
    fn a_failed_fee_bump_leaves_a_signed_send_signed() {
        let (memory, kv) = store();
        put(&memory, ID, encode(&send(versions(&[7, 9]))));
        assert_eq!(event(&kv, &[], &failed_event(FIRST)), None);
        assert_eq!(read(&kv, ID), send(versions(&[7, 9])));
    }

    #[test]
    fn a_signature_overrides_a_failure_recorded_for_the_same_attempt() {
        let (memory, kv) = store();
        let interrupted = Recorded::Failed(OnchainSendFailure::Interrupted);
        put(&memory, ID, encode(&send(interrupted)));
        let channels = [channel(vec![candidate(FIRST, negotiated(7))])];
        assert_eq!(
            event(&kv, &channels, &signed_event(Some(FIRST), 7)),
            Some(ID)
        );
        assert_eq!(read(&kv, ID), send_built(versions(&[7])));
        assert!(matches!(
            begin(&kv, &Ldk::default(), request()),
            Err(Existing::Underway(_))
        ));
    }

    #[test]
    fn a_failed_negotiation_fails_an_unsigned_send_with_ldks_reason() {
        let (memory, kv) = store();
        put(&memory, ID, encode(&send(Recorded::Negotiating)));
        assert_eq!(event(&kv, &[], &failed_event(FIRST)), Some(ID));
        let failed = send(Recorded::Failed(OnchainSendFailure::PeerDisconnected));
        assert_eq!(read(&kv, ID), failed);
        assert_eq!(event(&kv, &[], &failed_event(FIRST)), None);
        assert_eq!(read(&kv, ID), failed);
    }

    #[test]
    fn an_event_of_no_send_changes_none() {
        let (memory, kv) = store();
        put(&memory, ID, encode(&send(Recorded::Negotiating)));
        for other in [
            signed_event(None, 7),
            signed_event(Some(SECOND), 7),
            failed_event(SECOND),
        ] {
            assert_eq!(event(&kv, &[], &other), None);
        }
        assert_eq!(read(&kv, ID), send(Recorded::Negotiating));
    }

    #[test]
    fn at_start_an_unsigned_send_ldk_has_nothing_of_is_interrupted() {
        for channels in [vec![], vec![usable_channel()]] {
            let (memory, kv) = store();
            put(&memory, ID, encode(&send(Recorded::Negotiating)));
            repair_idle(&kv, &channels).unwrap();
            assert_eq!(
                read(&kv, ID),
                send(Recorded::Failed(OnchainSendFailure::Interrupted))
            );
        }
    }

    #[test]
    fn at_start_a_signed_send_is_never_interrupted_and_a_failed_one_keeps_its_reason() {
        for recorded in [
            versions(&[7]),
            versions(&[7, 9]),
            Recorded::Failed(OnchainSendFailure::CounterpartyAborted),
        ] {
            let (memory, kv) = store();
            put(&memory, ID, encode(&send(recorded.clone())));
            repair_idle(&kv, &[]).unwrap();
            assert_eq!(read(&kv, ID), send(recorded));
        }
    }

    #[test]
    fn a_splice_that_signs_and_closes_between_the_reads_shows_in_one_of_them() {
        let listed = channel(vec![candidate(
            SECOND,
            SpliceCandidateStatus::WaitingOnQuiescence,
        )]);
        // What LDK has of the splice moves on as soon as either is read.
        let is_live = Cell::new(true);
        let asked = RefCell::new(Vec::new());
        let order = RefCell::new(Vec::new());
        let read = read_splices(
            vec![FIRST, SECOND],
            7,
            std::slice::from_ref(&listed),
            |splice| {
                order.borrow_mut().push("pending");
                asked.borrow_mut().push(splice);
                splice == SECOND && is_live.replace(false)
            },
            |splices| {
                if splices.len() > 1 {
                    order.borrow_mut().push("rounds");
                    assert_eq!(splices, [FIRST, SECOND]);
                } else {
                    order.borrow_mut().push("owner");
                }
                if is_live.replace(false) {
                    Vec::new()
                } else {
                    vec![round(7, SIGNED)]
                }
            },
        );
        assert_eq!(asked.into_inner(), [FIRST, SECOND]);
        assert_eq!(
            order.into_inner(),
            ["pending", "pending", "owner", "owner", "rounds"]
        );
        assert_eq!(read.candidates, [SECOND]);
        assert_eq!(read.pending, [SECOND]);
        assert_eq!(read.rounds, [round(7, SIGNED)]);
    }

    /// Every way a round of a send can stand, `None` for no round.
    fn every_round() -> [Option<SpliceOutRound>; 6] {
        [
            None,
            Some(round(7, DEAD)),
            Some(round(7, UNDECIDED)),
            Some(round(7, SIGNED)),
            Some(beaten(7, 99, SIGNED)),
            Some(confirmed(7, 1)),
        ]
    }

    #[test]
    fn settling_fails_a_negotiating_send_only_if_nothing_of_it_is_left() {
        let ended = |user_splice_id| Ended {
            user_splice_id,
            why: OnchainSendFailure::PeerDisconnected,
        };
        let is_confirmed = Recorded::Signed(SignedRecord::one(uncosted(7)));
        let failed = Recorded::Failed(OnchainSendFailure::PeerDisconnected);
        for (ended, pending, ends_as) in [
            (None, false, Some(interrupted())),
            (None, true, None),
            (Some(ended(SECOND)), false, Some(failed)),
            (Some(ended(SECOND)), true, None),
            (Some(ended(FIRST)), false, Some(interrupted())),
            (Some(ended(FIRST)), true, None),
        ] {
            for round in every_round() {
                let send = OnchainSend {
                    attempt: attempt(SECOND),
                    replaced: vec![FIRST],
                    ..send(Recorded::Negotiating)
                };
                let expected = match &round {
                    None => ends_as.clone(),
                    Some(round) if round.state == DEAD => ends_as.clone(),
                    Some(round) if round.status == confirmed(7, 1).status => {
                        Some(is_confirmed.clone())
                    }
                    Some(_) => None,
                };
                let splices = Splices {
                    pending: pending.then_some(SECOND).into_iter().collect(),
                    rounds: round.into_iter().collect(),
                    ..Splices::default()
                };
                assert_eq!(
                    send.settled(
                        &view_of(splices.clone()),
                        ended.map(EndedAttempt::Splice),
                        Settle::AtStart
                    )
                    .map(|send| send.recorded),
                    expected,
                    "{ended:?}, {splices:?}"
                );
            }
        }
    }

    #[test]
    fn settling_a_failed_or_signed_send_changes_it_only_if_an_unrecorded_round_confirmed() {
        let one = |byte| Recorded::Signed(SignedRecord::one(uncosted(byte)));
        let both = Recorded::Signed(SignedRecord {
            versions: Versions {
                first: uncosted(9),
                later: vec![uncosted(7)],
            },
            bump_splices: Vec::new(),
            pending_direct_bump: None,
            latest_direct_bump: None,
        });
        let ended = Ended {
            user_splice_id: FIRST,
            why: OnchainSendFailure::ChannelClosing,
        };
        for (recorded, once_confirmed) in [
            (
                Recorded::Failed(OnchainSendFailure::CounterpartyAborted),
                Some(one(7)),
            ),
            (one(7), None),
            (one(9), Some(both)),
        ] {
            for round in every_round() {
                let expected = round
                    .as_ref()
                    .filter(|round| round.status == confirmed(7, 1).status)
                    .and(once_confirmed.clone());
                for (pending, ended) in [(false, None), (true, None), (false, Some(ended))] {
                    let splices = Splices {
                        pending: pending.then_some(FIRST).into_iter().collect(),
                        rounds: round.clone().into_iter().collect(),
                        ..Splices::default()
                    };
                    assert_eq!(
                        send(recorded.clone())
                            .settled(
                                &view_of(splices.clone()),
                                ended.map(EndedAttempt::Splice),
                                Settle::AtStart,
                            )
                            .map(|send| send.recorded),
                        expected,
                        "{recorded:?}, {splices:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_failure_queued_before_a_crash_ends_no_attempt_ldk_has_again() {
        for (sent, reported) in [(send(Recorded::Negotiating), FIRST), (retried(), SECOND)] {
            let (memory, kv) = store();
            put(&memory, ID, encode(&sent));
            let failed = failed_event(reported);
            let is_back = Ldk::with_pending(&[reported]);
            assert_eq!(replayed(&kv, &is_back, &failed), None);
            repair_by(&kv, &is_back).unwrap();
            assert_eq!(read(&kv, ID), sent);
            // LDK reports it again, now that the node runs.
            assert_eq!(live(&kv, &is_back, &failed), Some(ID));
        }

        let (memory, kv) = store();
        put(&memory, ID, encode(&send(Recorded::Negotiating)));
        assert_eq!(
            replayed(&kv, &Ldk::default(), &failed_event(FIRST)),
            Some(ID)
        );
        assert_eq!(
            read(&kv, ID).recorded,
            Recorded::Failed(OnchainSendFailure::PeerDisconnected)
        );
    }

    #[test]
    fn a_failed_send_whose_attempt_a_crash_brought_back_reads_as_negotiating_until_it_ends() {
        let (memory, kv) = store();
        put(&memory, ID, encode(&send(Recorded::Negotiating)));
        // The LSP aborts before LDK Node has a record of the round.
        assert_eq!(
            live(&kv, &Ldk::with_pending(&[FIRST]), &failed_event(FIRST)),
            Some(ID)
        );
        let why = Shown::Failed(OnchainSendFailure::PeerDisconnected);
        assert_eq!(shown(&kv, &Ldk::default()), why);

        // A crash before LDK writes the abort: the negotiation is back.
        let is_back = Ldk::with_pending(&[FIRST]);
        repair_by(&kv, &is_back).unwrap();
        assert_eq!(shown(&kv, &is_back), Shown::Negotiating);
        assert!(!may_retry(&kv, &is_back));

        let (ended, signed) = (Ldk::default(), Ldk::with_rounds(&[round(7, SIGNED)]));
        assert_eq!(live(&kv, &is_back, &failed_event(FIRST)), None);
        assert_eq!(shown(&kv, &ended), why);
        assert!(may_retry(&kv, &ended));
        assert_eq!(live(&kv, &signed, &signed_event(Some(FIRST), 7)), Some(ID));
        assert_eq!(
            shown(&kv, &signed),
            shown_as(SignedState::Confirming, uncosted(7))
        );
        assert!(!may_retry(&kv, &signed));
    }

    #[test]
    fn a_retry_waits_until_ldk_has_dropped_the_report_of_the_attempt_before() {
        let (memory, kv) = store();
        put(&memory, ID, encode(&send(Recorded::Negotiating)));
        let undrained = Ldk::with_pending(&[FIRST]);
        assert_eq!(live(&kv, &undrained, &failed_event(FIRST)), Some(ID));
        assert!(!may_retry(&kv, &undrained));

        let drained = Ldk::default();
        assert!(may_retry(&kv, &drained));
        assert!(matches!(
            begin(&kv, &undrained, request()),
            Err(Existing::Underway(_))
        ));
        begin(&kv, &drained, request()).unwrap();
        assert!(!may_retry(&kv, &drained));
    }

    #[test]
    fn a_retry_may_begin_only_once_the_send_failed_and_nothing_of_it_is_left() {
        for recorded in [Recorded::Negotiating, interrupted(), versions(&[9])] {
            for round in every_round() {
                for pending in [None, Some(FIRST), Some(SECOND)] {
                    let sent = OnchainSend {
                        attempt: attempt(SECOND),
                        replaced: vec![FIRST],
                        ..send(recorded.clone())
                    };
                    let expected = recorded == interrupted()
                        && pending.is_none()
                        && round.as_ref().is_none_or(|round| round.state == DEAD);
                    let splices = Splices {
                        pending: pending.into_iter().collect(),
                        rounds: round.clone().into_iter().collect(),
                        ..Splices::default()
                    };
                    assert_eq!(
                        sent.may_retry(&view_of(splices.clone())),
                        expected,
                        "{recorded:?}, {splices:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_send_is_open_until_every_round_is_decided_six_blocks_deep() {
        let at = |best_height, rounds: &[SpliceOutRound]| Splices {
            best_height,
            rounds: rounds.to_vec(),
            ..Splices::default()
        };
        // `beaten` is by a transaction of block 100.
        for (is_open, splices) in [
            (false, at(100, &[])),
            (true, at(100, &[round(7, DEAD)])),
            (true, at(100, &[round(7, UNDECIDED)])),
            (true, at(100, &[round(7, SIGNED)])),
            (true, at(104, &[beaten(7, 9, DEAD)])),
            (false, at(105, &[beaten(7, 9, DEAD)])),
            // LDK Node has yet to call it dead, and says so with an event.
            (true, at(105, &[beaten(7, 9, SIGNED)])),
            (true, at(105, &[confirmed(7, 5)])),
            (false, at(105, &[confirmed(7, 6)])),
            (false, at(105, &[beaten(7, 9, DEAD), confirmed(9, 6)])),
            (true, at(105, &[beaten(7, 9, DEAD), round(5, SIGNED)])),
        ] {
            assert_eq!(splices.is_open(), is_open, "{splices:?}");
        }
        let pending = Ldk::with_pending(&[FIRST]).splices(&[FIRST]);
        assert!(pending.is_open());
    }

    #[test]
    fn a_status_change_settles_each_open_send_with_one_read_and_no_other() {
        let memory = Arc::new(Memory::default());
        let failed = Recorded::Failed(OnchainSendFailure::ChannelClosing);
        for (byte, recorded) in [
            (1, versions(&[1])),
            (2, interrupted()),
            (3, failed),
            (4, versions(&[4])),
            (5, interrupted()),
            (6, Recorded::Negotiating),
        ] {
            let sent = OnchainSend {
                recorded,
                ..unsigned(byte)
            };
            put(&memory, id(byte), encode(&sent));
        }
        let of = |byte: u8, round| (UserSpliceId(byte.into()), round);
        let mut ldk = Ldk {
            best_height: 105,
            pending: vec![UserSpliceId(6)],
            rounds: vec![
                of(1, confirmed(1, 6)),
                of(2, beaten(2, 99, DEAD)),
                of(4, round(4, SIGNED)),
                of(5, round(5, DEAD)),
            ],
            ..Ldk::default()
        };
        let reads = Arc::new(AtomicUsize::new(0));
        let kv = KvStore::from_store(Interleaved {
            reads: Arc::clone(&reads),
            ..Interleaved::over(&memory, usize::MAX)
        });
        let open = || {
            let mut open = kv.onchain_sends.open();
            open.sort_unstable_by_key(|id| id.0);
            open
        };
        repair_by(&kv, &ldk).unwrap();
        assert_eq!(reads.swap(0, Ordering::SeqCst), 6);
        assert_eq!(open(), [id(4), id(5), id(6)]);

        // A crash brought the round of the failed send back, and it confirms.
        ldk.rounds[3] = of(5, confirmed(5, 6));
        hear(&kv, &ldk, &status_event()).unwrap();
        assert_eq!(reads.swap(0, Ordering::SeqCst), 3);
        assert_eq!(open(), [id(4), id(6)]);
        assert!(matches!(read(&kv, id(5)).recorded, Recorded::Signed(_)));

        reads.store(0, Ordering::SeqCst);
        block_on(begin_unasked(&kv, id(7), request(), ESTIMATE));
        assert_eq!(open(), [id(4), id(6), id(7)]);
        assert_eq!(reads.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_send_whose_change_is_not_written_stays_open_and_its_event_is_an_error() {
        let memory = Arc::new(Memory::default());
        put(&memory, ID, encode(&send(Recorded::Negotiating)));
        let kv = interleaved(&memory, 0);
        repair_by(&kv, &Ldk::with_rounds(&[round(7, SIGNED)])).unwrap();
        let ldk = Ldk::with_rounds(&[confirmed(7, 6)]);
        for event in [status_event(), signed_event(Some(FIRST), 7)] {
            assert!(matches!(
                hear(&kv, &ldk, &event),
                Err(SettleError::Kv(KvError::Io { .. }))
            ));
            assert_eq!(read(&kv, ID), send(Recorded::Negotiating));
            assert_eq!(kv.onchain_sends.open(), [ID]);
        }
    }

    #[test]
    fn a_send_whose_round_dies_before_ldk_drops_the_failures_report_still_fails() {
        let (memory, kv) = store();
        put(&memory, ID, encode(&send(Recorded::Negotiating)));
        let ldk = Ldk {
            pending: vec![FIRST],
            ..Ldk::with_rounds(&[round(7, SIGNED)])
        };
        assert_eq!(live(&kv, &ldk, &failed_event(FIRST)), None);

        // LDK has yet to drop the report, and says nothing once it does.
        let ldk = Ldk {
            pending: vec![FIRST],
            ..Ldk::with_rounds(&[beaten(7, 99, DEAD)])
        };
        assert_eq!(live(&kv, &ldk, &status_event()), Some(ID));
        assert_eq!(
            read(&kv, ID),
            send(Recorded::Failed(OnchainSendFailure::PeerDisconnected))
        );

        // A start forgets the report, as a crash can have brought the attempt back.
        let (memory, kv) = store();
        put(&memory, ID, encode(&send(Recorded::Negotiating)));
        assert_eq!(live(&kv, &ldk, &status_event()), None);
        repair_by(&kv, &ldk).unwrap();
        assert_eq!(live(&kv, &ldk, &status_event()), None);
    }

    #[test]
    fn a_report_of_a_failure_is_kept_until_its_send_settles() {
        let (memory, kv) = store();
        let kept = || {
            let reported = kv.onchain_sends.reported.lock().unwrap();
            let mut kept: Vec<_> = reported.clone().into_iter().collect();
            kept.sort_unstable_by_key(|(id, _)| id.0);
            kept
        };
        let other = UserSpliceId(200);
        let ended = |user_splice_id| Ended {
            user_splice_id,
            why: OnchainSendFailure::PeerDisconnected,
        };
        put(&memory, id(200), encode(&unsigned(200)));
        put(&memory, ID, encode(&send(Recorded::Negotiating)));
        // `other` stays negotiating because its round is still undecided, so its report stays
        // even once LDK no longer calls it pending.
        let other_undecided = Ldk {
            pending: vec![other],
            rounds: vec![(other, round(20, UNDECIDED))],
            ..Ldk::default()
        };
        live(&kv, &other_undecided, &failed_event(other));
        assert_eq!(kept(), [(id(200), vec![ended(other)])]);
        let other_drained = Ldk {
            rounds: vec![(other, round(20, UNDECIDED))],
            ..Ldk::default()
        };
        block_on(kv.settle_onchain_send(
            &ActivityStore::new(kv.clone()),
            id(200),
            Queued::SinceTheStart,
            Observe::OutsideLoop,
            &other_drained.oracle(),
        ))
        .unwrap();
        assert_eq!(kept(), [(id(200), vec![ended(other)])]);

        // Once `ID` settles to `Failed`, its report is dropped immediately while `other`'s stays.
        let mut splice = FIRST;
        for _ in 0..3 {
            let undrained = Ldk {
                pending: vec![splice],
                rounds: vec![(other, round(20, UNDECIDED))],
                ..Ldk::default()
            };
            live(&kv, &undrained, &failed_event(splice));
            assert_eq!(kept(), [(id(200), vec![ended(other)])]);
            assert!(!may_retry(&kv, &undrained));

            block_on(kv.settle_onchain_send(
                &ActivityStore::new(kv.clone()),
                ID,
                Queued::SinceTheStart,
                Observe::OutsideLoop,
                &Ldk::default().oracle(),
            ))
            .unwrap();
            assert!(may_retry(&kv, &Ldk::default()));
            splice = begin(&kv, &Ldk::default(), request()).unwrap();
        }

        // Once `other`'s round dies, the kept report settles it with LDK's original reason and drops.
        let other_dead = Ldk {
            rounds: vec![(other, round(20, DEAD))],
            ..Ldk::default()
        };
        hear(&kv, &other_dead, &failed_event(splice)).unwrap();
        assert_eq!(
            read(&kv, id(200)).recorded,
            Recorded::Failed(OnchainSendFailure::PeerDisconnected)
        );
        assert_eq!(kept(), []);
    }

    #[test]
    fn an_accepted_send_ends_while_running_only_by_a_persisted_failure_or_six_deep_loss() {
        let (memory, kv) = store();
        put(&memory, ID, encode(&send(Recorded::Negotiating)));
        repair_by(&kv, &Ldk::with_pending(&[FIRST])).unwrap();

        // Drop-before-event gap: LDK drops the splice in memory before queuing its failure, so
        // pending is empty and an unsigned round reads Dead (or no round exists). Must stay
        // Negotiating and open.
        for gap in [
            Ldk::default(),
            Ldk::with_rounds(&[round(7, DEAD)]),
            Ldk {
                best_height: 104,
                ..Ldk::with_rounds(&[beaten(7, 99, DEAD)])
            },
        ] {
            assert_eq!(live(&kv, &gap, &status_event()), None, "{gap:?}");
            assert_eq!(read(&kv, ID), send(Recorded::Negotiating));
            assert_eq!(kv.onchain_sends.open(), [ID]);
        }

        // Case 1 refused while a listed channel still holds a waiting or negotiating candidate.
        for status in [
            SpliceCandidateStatus::WaitingOnQuiescence,
            SpliceCandidateStatus::WaitingOnLock,
            SpliceCandidateStatus::AwaitingAck {
                is_initiator: true,
                funding_feerate_sat_per_1000_weight: 500,
            },
            SpliceCandidateStatus::ConstructingTransaction {
                is_initiator: true,
                funding_feerate_sat_per_1000_weight: 500,
                new_channel_value_satoshis: 40_000,
            },
            SpliceCandidateStatus::AwaitingSignatures {
                is_initiator: true,
                funding_feerate_sat_per_1000_weight: 500,
                new_channel_value_satoshis: 40_000,
                txid: txid(7),
            },
        ] {
            let with_candidate = Ldk {
                pending: vec![FIRST],
                channels: vec![channel(vec![candidate(FIRST, status)])],
                ..Ldk::default()
            };
            assert_eq!(live(&kv, &with_candidate, &failed_event(FIRST)), None);
            assert_eq!(read(&kv, ID), send(Recorded::Negotiating));
        }

        // Once the candidate is gone, the kept report settles the send on ChannelReady.
        assert_eq!(live(&kv, &Ldk::default(), &channel_ready_event()), Some(ID));
        assert_eq!(
            read(&kv, ID).recorded,
            Recorded::Failed(OnchainSendFailure::PeerDisconnected)
        );
    }

    #[test]
    fn case_two_settles_on_channel_ready_only_once_every_round_is_six_deep_and_nothing_is_pending()
    {
        let (memory, kv) = store();
        put(&memory, ID, encode(&send(Recorded::Negotiating)));
        repair_by(&kv, &Ldk::with_rounds(&[round(7, SIGNED)])).unwrap();

        // Still pending while the sibling splice locks, even at six blocks deep.
        let still_pending = Ldk {
            best_height: 105,
            pending: vec![FIRST],
            ..Ldk::with_rounds(&[beaten(7, 99, DEAD)])
        };
        assert_eq!(live(&kv, &still_pending, &status_event()), None);
        assert_eq!(read(&kv, ID), send(Recorded::Negotiating));

        // Once ChannelReady arrives and pending is empty, Case 2 settles it.
        let deep_and_clear = Ldk {
            best_height: 105,
            ..Ldk::with_rounds(&[beaten(7, 99, DEAD)])
        };
        assert_eq!(live(&kv, &deep_and_clear, &channel_ready_event()), Some(ID));
        assert_eq!(read(&kv, ID), send(interrupted()));
    }

    #[test]
    fn a_retried_send_does_not_end_by_an_earlier_attempts_six_deep_round() {
        let (memory, kv) = store();
        let retried = OnchainSend {
            attempt: attempt(SECOND),
            replaced: vec![FIRST],
            ..send(Recorded::Negotiating)
        };
        put(&memory, ID, encode(&retried));
        // LDK accepted the retry (`SECOND`) while `FIRST` has an old six-deep beaten round.
        let active = Ldk {
            best_height: 105,
            pending: vec![SECOND],
            rounds: vec![(FIRST, beaten(7, 99, DEAD))],
            ..Ldk::default()
        };
        repair_by(&kv, &active).unwrap();

        // `SECOND` enters the drop-before-event gap with no round of its own; `FIRST`'s six-deep
        // round must not trigger Case 2 for `SECOND`.
        let gap = Ldk {
            best_height: 105,
            rounds: vec![(FIRST, beaten(7, 99, DEAD))],
            ..Ldk::default()
        };
        assert_eq!(live(&kv, &gap, &status_event()), None);
        assert_eq!(read(&kv, ID), retried);
        assert_eq!(kv.onchain_sends.open(), [ID]);

        // Once `SECOND`'s own persisted failure arrives, Case 1 ends it.
        assert_eq!(live(&kv, &gap, &failed_event(SECOND)), Some(ID));
        assert_eq!(
            read(&kv, ID).recorded,
            Recorded::Failed(OnchainSendFailure::PeerDisconnected)
        );
    }

    #[test]
    fn two_accepted_attempts_may_end_by_report_and_six_deep_loss_respectively() {
        let (memory, kv) = store();
        let retried = OnchainSend {
            attempt: attempt(SECOND),
            replaced: vec![FIRST],
            ..send(Recorded::Negotiating)
        };
        put(&memory, ID, encode(&retried));
        let active = Ldk {
            best_height: 105,
            pending: vec![FIRST],
            rounds: vec![(SECOND, round(7, UNDECIDED))],
            ..Ldk::default()
        };
        repair_by(&kv, &active).unwrap();

        // `FIRST` ends by persisted failure while `SECOND`'s round is still undecided.
        assert_eq!(live(&kv, &active, &failed_event(FIRST)), None);
        assert_eq!(read(&kv, ID), retried);

        // Once `SECOND`'s round is beaten six blocks deep, both accepted attempts have ended.
        let deep = Ldk {
            best_height: 105,
            pending: vec![FIRST],
            rounds: vec![(SECOND, beaten(7, 99, DEAD))],
            ..Ldk::default()
        };
        assert_eq!(live(&kv, &deep, &status_event()), Some(ID));
        assert_eq!(read(&kv, ID).recorded, interrupted());
    }

    #[test]
    fn splice_negotiated_and_failed_settle_other_open_sends() {
        let (memory, kv) = store();
        put(&memory, id(1), encode(&unsigned(1)));
        put(&memory, id(2), encode(&unsigned(2)));
        let ldk = Ldk {
            best_height: 105,
            rounds: vec![
                (UserSpliceId(1), round(1, SIGNED)),
                (UserSpliceId(2), round(2, SIGNED)),
            ],
            ..Ldk::default()
        };
        repair_by(&kv, &ldk).unwrap();

        // Send 2's round is beaten 6 deep; an unrelated SpliceNegotiated for send 1 settles send 2.
        let after = Ldk {
            best_height: 105,
            rounds: vec![
                (UserSpliceId(1), round(1, SIGNED)),
                (UserSpliceId(2), beaten(2, 99, DEAD)),
            ],
            ..Ldk::default()
        };
        hear(&kv, &after, &signed_event(Some(UserSpliceId(1)), 1)).unwrap();
        assert_eq!(read(&kv, id(2)).recorded, interrupted());
    }

    #[test]
    fn a_signature_records_every_confirmed_round_before_the_send_is_closed() {
        let (memory, kv) = store();
        let sent = OnchainSend {
            attempt: attempt(SECOND),
            replaced: vec![FIRST],
            ..send(Recorded::Negotiating)
        };
        put(&memory, ID, encode(&sent));
        let undecided = Ldk {
            rounds: vec![(SECOND, round(9, SIGNED))],
            ..Ldk::default()
        };
        repair_by(&kv, &undecided).unwrap();
        assert_eq!(kv.onchain_sends.open(), [ID]);

        // The first attempt's signature is late, and the second's never comes.
        let decided = Ldk {
            best_height: 105,
            rounds: vec![(FIRST, beaten(7, 99, DEAD)), (SECOND, confirmed(9, 6))],
            ..Ldk::default()
        };
        live(&kv, &decided, &signed_event(Some(FIRST), 7));
        assert_eq!(kv.onchain_sends.open(), []);
        let both = Versions::one(uncosted(7)).with(uncosted(9), |_, _| false);
        assert_eq!(
            read(&kv, ID).recorded,
            Recorded::Signed(SignedRecord {
                versions: both,
                bump_splices: Vec::new(),
                pending_direct_bump: None,
                latest_direct_bump: None,
            })
        );
    }

    #[test]
    fn what_ldk_built_and_the_order_of_the_rounds_do_not_depend_on_the_order_of_the_events() {
        let listed = Ldk::listing(&[channel(vec![
            candidate(FIRST, negotiated(7)),
            candidate(FIRST, negotiated(9)),
        ])]);
        let bumped = Ldk {
            rounds: vec![(FIRST, beaten(7, 9, SIGNED)), (FIRST, confirmed(9, 1))],
            ..listed.clone()
        };
        let signed = |byte| signed_event(Some(FIRST), byte);
        for events in [
            [signed(7), signed(9), status_event()],
            [status_event(), signed(7), signed(9)],
            [signed(9), status_event(), signed(7)],
        ] {
            let (memory, kv) = store();
            put(&memory, ID, encode(&send(Recorded::Negotiating)));
            repair_by(&kv, &Ldk::with_rounds(&[round(7, SIGNED)])).unwrap();
            for event in &events {
                live(&kv, &bumped, event);
            }
            assert_eq!(read(&kv, ID), send_built(versions(&[7, 9])), "{events:?}");
        }

        // The round is on record from when LDK did not list it.
        let (memory, kv) = store();
        let known = Recorded::Signed(SignedRecord::one(uncosted(7)));
        put(&memory, ID, encode(&send(known)));
        assert_eq!(live(&kv, &listed, &signed(7)), Some(ID));
        assert_eq!(read(&kv, ID), send_built(versions(&[7])));
    }

    #[test]
    fn rounds_of_two_fundings_keep_the_order_they_were_recorded_in() {
        // The first round's funding was spent for good by another splice, so LDK Node lists it last.
        let rounds = vec![(FIRST, round(9, SIGNED)), (FIRST, beaten(7, 99, DEAD))];
        let ldk = Ldk {
            rounds,
            ..Ldk::listing(&[channel(vec![
                candidate(FIRST, negotiated(7)),
                candidate(FIRST, negotiated(9)),
            ])])
        };
        for order in [[7, 9], [9, 7]] {
            let (memory, kv) = store();
            put(&memory, ID, encode(&send(Recorded::Negotiating)));
            for byte in order {
                live(&kv, &ldk, &signed_event(Some(FIRST), byte));
            }
            assert_eq!(read(&kv, ID).recorded, versions(&order));
            // Only which transaction is named depends on the order.
            assert_eq!(
                shown(&kv, &ldk),
                shown_as(SignedState::Confirming, version(order[1]))
            );
        }
    }

    #[test]
    fn a_version_goes_before_the_first_that_was_negotiated_after_it() {
        for (stored, added, ends_as) in [
            (vec![5], 3, vec![3, 5]),
            (vec![3, 7], 5, vec![3, 5, 7]),
            (vec![3, 5], 7, vec![3, 5, 7]),
            (vec![3, 5], 5, vec![3, 5]),
        ] {
            let Recorded::Signed(known) = versions(&stored) else {
                unreachable!()
            };
            let after = known
                .versions
                .with(version(added), |first, second| first < second);
            assert_eq!(
                Recorded::Signed(SignedRecord {
                    versions: after,
                    bump_splices: Vec::new(),
                    pending_direct_bump: None,
                    latest_direct_bump: None,
                }),
                versions(&ends_as)
            );
        }
    }

    #[test]
    fn at_start_each_crash_point_of_a_send_leaves_it_as_what_may_still_be_paid() {
        let negotiating = Recorded::Negotiating;
        let pending = |rounds: &[SpliceOutRound]| Ldk {
            pending: vec![FIRST],
            ..Ldk::with_rounds(rounds)
        };
        for (point, recorded, ldk, after) in [
            (
                "LDK has nothing",
                &negotiating,
                Ldk::default(),
                interrupted(),
            ),
            (
                "only LDK Node recorded the round",
                &negotiating,
                Ldk::with_rounds(&[round(7, DEAD)]),
                interrupted(),
            ),
            (
                "LDK Node's record of the round is missing",
                &negotiating,
                pending(&[]),
                Recorded::Negotiating,
            ),
            (
                "the monitor lacks the round",
                &negotiating,
                pending(&[round(7, UNDECIDED)]),
                Recorded::Negotiating,
            ),
            (
                "the monitor has the round and LDK reported nothing",
                &negotiating,
                Ldk::with_rounds(&[round(7, SIGNED)]),
                Recorded::Negotiating,
            ),
            (
                "the close is written and the monitor's update is not",
                &negotiating,
                Ldk::with_rounds(&[round(7, DEAD)]),
                interrupted(),
            ),
            (
                "the version is of a close LDK lost",
                &versions(&[7]),
                pending(&[round(7, UNDECIDED)]),
                versions(&[7]),
            ),
        ] {
            let (memory, kv) = store();
            put(&memory, ID, encode(&send(recorded.clone())));
            repair_by(&kv, &ldk).unwrap();
            assert_eq!(read(&kv, ID), send(after), "{point}");
        }
    }

    #[test]
    fn at_start_a_send_gains_every_confirmed_round_and_no_other() {
        // LDK lists each round as negotiated.
        let channels = [channel(vec![
            candidate(FIRST, negotiated(5)),
            candidate(FIRST, negotiated(7)),
            candidate(SECOND, negotiated(9)),
        ])];
        let ldk = Ldk {
            rounds: vec![
                (FIRST, beaten(5, 7, SIGNED)),
                (FIRST, confirmed(7, 1)),
                (SECOND, confirmed(9, 2)),
                (UserSpliceId(3), confirmed(3, 1)),
            ],
            ..Ldk::listing(&channels)
        };
        for (recorded, repaired) in [
            (interrupted(), versions(&[7, 9])),
            (Recorded::Negotiating, versions(&[7, 9])),
            (versions(&[7]), versions(&[7, 9])),
            (versions(&[3, 7]), versions(&[3, 7, 9])),
            (versions(&[7, 9]), versions(&[7, 9])),
        ] {
            let (memory, kv) = store();
            let retried = OnchainSend {
                attempt: attempt(SECOND),
                replaced: vec![FIRST],
                ..send(recorded)
            };
            put(&memory, ID, encode(&retried));
            repair_by(&kv, &ldk).unwrap();
            assert_eq!(read(&kv, ID).recorded, repaired);
        }
    }

    fn shown(kv: &KvStore, ldk: &Ldk) -> Shown {
        let send = read(kv, ID);
        send.shown(&ldk.view(ID, &send.query(ID), ldk.fail_stopped).unwrap())
    }

    fn may_retry(kv: &KvStore, ldk: &Ldk) -> bool {
        let send = read(kv, ID);
        send.may_retry(&ldk.view(ID, &send.query(ID), ldk.fail_stopped).unwrap())
    }

    fn shown_as(state: SignedState, version: SignedVersion) -> Shown {
        Shown::Signed(SignedSend { state, version })
    }

    fn confirmed_at(depth: u32) -> SignedState {
        SignedState::Confirmed {
            confirmations: NonZeroU32::new(depth).unwrap(),
        }
    }

    /// A send whose signatures left before a crash and that LDK reported as failed after it.
    fn reported_failed_though_signed() -> (Arc<Memory>, KvStore) {
        let (memory, kv) = store();
        put(&memory, ID, encode(&send(Recorded::Negotiating)));
        let ldk = Ldk::with_rounds(&[round(7, SIGNED)]);
        assert_eq!(live(&kv, &ldk, &failed_event(FIRST)), None);
        assert_eq!(read(&kv, ID), send(Recorded::Negotiating));
        assert_eq!(
            shown(&kv, &ldk),
            shown_as(SignedState::Confirming, uncosted(7))
        );
        assert!(matches!(
            begin(&kv, &ldk, request()),
            Err(Existing::Underway(_))
        ));
        (memory, kv)
    }

    #[test]
    fn a_send_ldk_reports_failed_though_it_was_signed_is_confirmed_once_its_round_is() {
        let (_, kv) = reported_failed_though_signed();
        let ldk = Ldk::with_rounds(&[confirmed(7, 1)]);
        assert_eq!(live(&kv, &ldk, &status_event()), Some(ID));
        assert_eq!(
            read(&kv, ID).recorded,
            Recorded::Signed(SignedRecord::one(uncosted(7)))
        );
        assert_eq!(shown(&kv, &ldk), shown_as(confirmed_at(1), uncosted(7)));
        assert_eq!(live(&kv, &ldk, &status_event()), None);
    }

    #[test]
    fn a_send_ldk_reports_failed_though_it_was_signed_fails_once_a_close_beats_it_for_good() {
        let (_, kv) = reported_failed_though_signed();
        let ldk = Ldk::with_rounds(&[beaten(7, 99, SIGNED)]);
        assert_eq!(live(&kv, &ldk, &status_event()), None);
        assert_eq!(
            shown(&kv, &ldk),
            shown_as(SignedState::Conflicted, uncosted(7))
        );
        assert!(!may_retry(&kv, &ldk));

        let ldk = Ldk::with_rounds(&[beaten(7, 99, DEAD)]);
        assert_eq!(live(&kv, &ldk, &status_event()), Some(ID));
        assert_eq!(
            shown(&kv, &ldk),
            Shown::Failed(OnchainSendFailure::PeerDisconnected)
        );
        assert!(may_retry(&kv, &ldk));
    }

    #[test]
    fn a_send_the_lsp_drops_before_it_commits_fails_at_once_and_can_be_retried() {
        let (memory, kv) = store();
        put(&memory, ID, encode(&send(Recorded::Negotiating)));
        let dead = Ldk {
            pending: vec![FIRST],
            ..Ldk::with_rounds(&[round(7, DEAD)])
        };
        assert_eq!(live(&kv, &dead, &failed_event(FIRST)), Some(ID));
        let drained = Ldk {
            pending: Vec::new(),
            ..dead
        };
        assert_eq!(
            shown(&kv, &drained),
            Shown::Failed(OnchainSendFailure::PeerDisconnected)
        );
        assert!(may_retry(&kv, &drained));
    }

    #[test]
    fn a_failure_of_a_round_nothing_rules_out_leaves_the_send_negotiating() {
        let (memory, kv) = store();
        put(&memory, ID, encode(&send(Recorded::Negotiating)));
        let ldk = Ldk::with_rounds(&[round(7, UNDECIDED)]);
        assert_eq!(live(&kv, &ldk, &failed_event(FIRST)), None);
        assert_eq!(live(&kv, &ldk, &status_event()), None);
        assert_eq!(shown(&kv, &ldk), Shown::Negotiating);
    }

    #[test]
    fn a_round_the_lsp_broadcasts_without_its_signatures_is_confirming_then_the_one_reported() {
        let (memory, kv) = store();
        put(&memory, ID, encode(&send(versions(&[7]))));
        let ldk = Ldk::with_rounds(&[round(7, SIGNED), round(9, SIGNED)]);
        repair_by(&kv, &ldk).unwrap();
        assert_eq!(live(&kv, &ldk, &status_event()), None);
        // The version on record is the one shown until something confirms.
        assert_eq!(
            shown(&kv, &ldk),
            shown_as(SignedState::Confirming, version(7))
        );
        let ldk = Ldk::with_rounds(&[beaten(7, 9, SIGNED), confirmed(9, 1)]);
        assert_eq!(shown(&kv, &ldk), shown_as(confirmed_at(1), uncosted(9)));
        assert_eq!(live(&kv, &ldk, &status_event()), Some(ID));
        assert_eq!(shown(&kv, &ldk), shown_as(confirmed_at(1), uncosted(9)));
    }

    fn by_rounds(rounds: &[SpliceOutRound]) -> SendView {
        view_of(Ldk::with_rounds(rounds).splices(&[FIRST]))
    }

    #[test]
    fn a_failed_send_reads_as_failed_only_while_no_round_of_it_may_confirm() {
        let failed = send(interrupted());
        let why = Shown::Failed(OnchainSendFailure::Interrupted);
        assert_eq!(failed.shown(&by_rounds(&[])), why);
        assert_eq!(
            failed.shown(&by_rounds(&[round(7, DEAD), round(9, DEAD)])),
            why
        );
        // A crash brought the round back.
        assert_eq!(
            failed.shown(&by_rounds(&[round(7, DEAD), round(9, UNDECIDED)])),
            Shown::Negotiating
        );
        assert_eq!(
            failed.shown(&by_rounds(&[round(7, SIGNED)])),
            shown_as(SignedState::Confirming, uncosted(7))
        );
    }

    #[test]
    fn a_version_ldk_node_does_not_know_is_confirming_and_a_first_block_counts_as_one() {
        let signed = send(versions(&[7]));
        assert_eq!(
            signed.shown(&by_rounds(&[])),
            shown_as(SignedState::Confirming, version(7))
        );
        assert_eq!(
            signed.shown(&by_rounds(&[confirmed(7, 0)])),
            shown_as(confirmed_at(1), version(7))
        );
        assert_eq!(
            signed.shown(&by_rounds(&[confirmed(7, 6)])),
            shown_as(confirmed_at(6), version(7))
        );
        assert_eq!(
            signed.shown(&by_rounds(&[beaten(7, 99, DEAD)])),
            shown_as(SignedState::Conflicted, version(7))
        );
    }

    fn id(byte: u8) -> OnchainSendId {
        OnchainSendId([byte; 32])
    }

    fn unsigned(byte: u8) -> OnchainSend {
        OnchainSend {
            attempt: attempt(UserSpliceId(byte.into())),
            ..send(Recorded::Negotiating)
        }
    }

    #[test]
    fn the_repair_and_the_search_for_an_events_send_read_every_page() {
        let (memory, kv) = store();
        for byte in 1..=5 {
            put(&memory, id(byte), encode(&unsigned(byte)));
        }
        // The oldest record is on the last page.
        assert_eq!(event(&kv, &[], &signed_event(Some(FIRST), 7)), Some(id(1)));
        repair_idle(&kv, &[]).unwrap();
        assert!(matches!(read(&kv, id(1)).recorded, Recorded::Signed(_)));
        for byte in 2..=5 {
            assert_eq!(
                read(&kv, id(byte)).recorded,
                Recorded::Failed(OnchainSendFailure::Interrupted)
            );
        }
    }

    #[test]
    fn an_unreadable_record_stops_no_start_blocks_its_id_and_is_never_written() {
        let (memory, kv) = store();
        let newer = [
            &[ONCHAIN_SEND_RECORD_VERSION + 1],
            &encode(&unsigned(3))[1..],
        ]
        .concat();
        let unreadable = [(id(3), newer), (id(4), vec![]), (id(5), vec![1, 2, 3])];
        put(&memory, id(1), encode(&unsigned(1)));
        for (id, bytes) in &unreadable {
            put(&memory, *id, bytes.clone());
        }
        memory
            .write(PRIMARY, ONCHAIN_PAYMENTS_SECONDARY, "no_id", vec![1])
            .unwrap();
        put(&memory, id(6), encode(&unsigned(6)));

        let awaited = channel(vec![candidate(UserSpliceId(3), negotiated(7))]);
        repair_idle(&kv, std::slice::from_ref(&awaited)).unwrap();
        assert_eq!(
            event(&kv, &[awaited], &signed_event(Some(UserSpliceId(3)), 7)),
            None
        );
        for byte in [1, 6] {
            assert_eq!(
                read(&kv, id(byte)).recorded,
                Recorded::Failed(OnchainSendFailure::Interrupted)
            );
        }
        for (id, bytes) in unreadable {
            let ldk = Ldk::default();
            let node = FakeNode::over(ldk.clone());
            let starting = block_on(SpliceSlot::default().start());
            let clear = kv.clear_onchain_send(
                ActivityStore::new(kv.clone()),
                starting,
                id,
                request(),
                node.clone(),
                patience(),
            );
            let cleared = block_on(clear).map(drop);
            let request = request();
            let activity = ActivityStore::new(kv.clone());
            let in_the_way =
                kv.no_onchain_send_in_the_way(&activity, id, &request, &node, patience());
            let in_the_way = block_on(in_the_way);
            let unread = |result: Result<(), OnchainSendError>| {
                let error = result.unwrap_err();
                match error.into_reason() {
                    OnchainSendReason::Unread(SettleError::Kv(error)) => error,
                    other => panic!("{other:?}"),
                }
            };
            let payment_err = match block_on(kv.onchain_payment(id, &ldk.oracle())).unwrap_err() {
                SettleError::Kv(error) => error,
                other => panic!("{other:?}"),
            };
            let refused = [
                unread(cleared),
                unread(in_the_way),
                payment_err,
                block_on(kv.onchain_send(id)).unwrap_err(),
            ];
            for refused in refused {
                assert!(
                    matches!(
                        &refused,
                        KvError::CorruptRecord { secondary, key, .. }
                            if *secondary == ONCHAIN_PAYMENTS_SECONDARY && **key == *id.to_string()
                    ),
                    "{refused:?}"
                );
            }
            block_on(kv.settle_onchain_send(
                &ActivityStore::new(kv.clone()),
                id,
                Queued::SinceTheStart,
                Observe::OutsideLoop,
                &Ldk::default().oracle(),
            ))
            .unwrap();
            assert_eq!(raw(&memory, id), bytes);
        }
    }

    /// A store in memory whose reads yield to other tasks, and whose writes fail once `writes` more
    /// have succeeded.
    struct Interleaved {
        /// Whether a write that fails is kept all the same.
        keeps_failed: bool,
        memory: PaginatedKVStoreSyncWrapper<Arc<Memory>>,
        reads: Arc<AtomicUsize>,
        writes: AtomicUsize,
    }

    impl Interleaved {
        fn over(memory: &Arc<Memory>, writes: usize) -> Self {
            Self {
                keeps_failed: false,
                memory: PaginatedKVStoreSyncWrapper(Arc::clone(memory)),
                reads: Arc::default(),
                writes: AtomicUsize::new(writes),
            }
        }
    }

    pub(crate) fn interleaved(memory: &Arc<Memory>, writes: usize) -> KvStore {
        KvStore::from_store(Interleaved::over(memory, writes))
    }

    /// Like [`interleaved`], but a write that fails is kept.
    pub(crate) fn keeping_failed(memory: &Arc<Memory>, writes: usize) -> KvStore {
        KvStore::from_store(Interleaved {
            keeps_failed: true,
            ..Interleaved::over(memory, writes)
        })
    }

    impl KVStore for Interleaved {
        fn read(
            &self,
            primary: &str,
            secondary: &str,
            key: &str,
        ) -> impl Future<Output = Result<Vec<u8>, io::Error>> + 'static + Send {
            if secondary == ONCHAIN_PAYMENTS_SECONDARY {
                self.reads.fetch_add(1, Ordering::SeqCst);
            }
            let read = KVStore::read(&self.memory, primary, secondary, key);
            async move {
                let read = read.await;
                tokio::task::yield_now().await;
                read
            }
        }

        fn write(
            &self,
            primary: &str,
            secondary: &str,
            key: &str,
            buf: Vec<u8>,
        ) -> impl Future<Output = Result<(), io::Error>> + 'static + Send {
            let track = secondary == ONCHAIN_PAYMENTS_SECONDARY;
            let left = if track {
                self.writes
                    .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                        left.checked_sub(1)
                    })
            } else {
                Ok(0)
            };
            let is_kept = !track || left.is_ok() || self.keeps_failed;
            let write = is_kept.then(|| KVStore::write(&self.memory, primary, secondary, key, buf));
            async move {
                if let Some(write) = write {
                    write.await?;
                }
                left.map(drop)
                    .map_err(|_| io::Error::new(io::ErrorKind::Other, "the crash"))
            }
        }

        fn remove(
            &self,
            primary: &str,
            secondary: &str,
            key: &str,
            lazy: bool,
        ) -> impl Future<Output = Result<(), io::Error>> + 'static + Send {
            KVStore::remove(&self.memory, primary, secondary, key, lazy)
        }

        fn list(
            &self,
            primary: &str,
            secondary: &str,
        ) -> impl Future<Output = Result<Vec<String>, io::Error>> + 'static + Send {
            KVStore::list(&self.memory, primary, secondary)
        }
    }

    impl PaginatedKVStore for Interleaved {
        fn list_paginated(
            &self,
            primary: &str,
            secondary: &str,
            page_token: Option<PageToken>,
        ) -> impl Future<Output = Result<PaginatedListResponse, io::Error>> + 'static + Send
        {
            PaginatedKVStore::list_paginated(&self.memory, primary, secondary, page_token)
        }
    }

    impl tender_ldk_engine::io::BatchKVStore for Interleaved {
        fn write_batch(
            &self,
            ops: Vec<tender_ldk_engine::io::BatchOp>,
        ) -> impl Future<Output = io::Result<()>> + 'static + Send {
            let track = ops.iter().any(|op| {
                matches!(
                    op,
                    tender_ldk_engine::io::BatchOp::Put {
                        secondary_namespace,
                        ..
                    } if secondary_namespace == ONCHAIN_PAYMENTS_SECONDARY
                )
            });
            let left = if track {
                self.writes
                    .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                        left.checked_sub(1)
                    })
            } else {
                Ok(0)
            };
            let is_kept = !track || left.is_ok() || self.keeps_failed;
            let write = is_kept
                .then(|| tender_ldk_engine::io::BatchKVStore::write_batch(&self.memory, ops));
            async move {
                if let Some(write) = write {
                    write.await?;
                }
                left.map(drop)
                    .map_err(|_| io::Error::new(io::ErrorKind::Other, "the crash"))
            }
        }
    }

    #[test]
    fn a_failure_never_overwrites_a_signature_written_at_the_same_time() {
        struct SlowOracle<'a>(&'a Ldk);
        impl SendOracle for SlowOracle<'_> {
            type Error = SettleError;

            async fn ask(
                &self,
                id: OnchainSendId,
                query: SendQuery,
            ) -> Result<SendView, SettleError> {
                let view = self.0.view(id, &query, self.0.fail_stopped)?;
                for _ in 0..20 {
                    tokio::task::yield_now().await;
                }
                Ok(view)
            }

            fn broadcast_prepared(
                &self,
                _id: OnchainSendId,
                _op_id: OnchainOperationId,
            ) -> impl Future<Output = Result<(), SettleError>> {
                ready(Ok(()))
            }
        }
        let memory = Arc::new(Memory::default());
        let kv = interleaved(&memory, usize::MAX);
        put(&memory, ID, encode(&send(Recorded::Negotiating)));
        let signed = signed_event(Some(FIRST), 7);
        let ldk = Ldk::default();
        let oracle = ldk.oracle();
        let slowly = SlowOracle(&ldk);
        block_on(async {
            let mut events = Vec::new();
            let activity = ActivityStore::new(kv.clone());
            let (signed, settled) = tokio::join!(
                record_event(
                    &kv,
                    &activity,
                    &signed,
                    Queued::SinceTheStart,
                    Some(&mut events),
                    &oracle,
                ),
                kv.settle_onchain_send(
                    &activity,
                    ID,
                    Queued::SinceTheStart,
                    Observe::OutsideLoop,
                    &slowly,
                ),
            );
            signed.unwrap();
            settled.unwrap();
        });
        assert_eq!(
            read(&kv, ID),
            send(Recorded::Signed(SignedRecord::one(uncosted(7))))
        );
    }

    #[test]
    fn ldk_is_asked_only_once_the_sends_lock_is_held() {
        struct CellOracle<'a>(&'a RefCell<Ldk>);
        impl SendOracle for CellOracle<'_> {
            type Error = SettleError;

            fn ask(
                &self,
                id: OnchainSendId,
                query: SendQuery,
            ) -> impl Future<Output = Result<SendView, SettleError>> {
                let ldk = self.0.borrow();
                ready(ldk.view(id, &query, ldk.fail_stopped))
            }

            fn broadcast_prepared(
                &self,
                _id: OnchainSendId,
                _op_id: OnchainOperationId,
            ) -> impl Future<Output = Result<(), SettleError>> {
                ready(Ok(()))
            }
        }
        let memory = Arc::new(Memory::default());
        let kv = interleaved(&memory, usize::MAX);
        put(&memory, ID, encode(&send(Recorded::Negotiating)));
        let ldk = RefCell::new(Ldk::default());
        let cell_oracle = CellOracle(&ldk);
        block_on(async {
            let held = kv.onchain_sends.lock(ID).await;
            let activity = ActivityStore::new(kv.clone());
            let settle = kv.settle_onchain_send(
                &activity,
                ID,
                Queued::SinceTheStart,
                Observe::OutsideLoop,
                &cell_oracle,
            );
            let ((), settled) = tokio::join!(
                async {
                    tokio::task::yield_now().await;
                    // LDK takes the splice while the attempt's task holds the lock.
                    *ldk.borrow_mut() = Ldk::with_pending(&[FIRST]);
                    drop(held);
                },
                settle,
            );
            settled.unwrap();
        });
        assert_eq!(read(&kv, ID), send(Recorded::Negotiating));
    }

    #[test]
    fn activity_write_io_error_returns_settle_activity_in_live_and_replay_hooks() {
        use tender_ldk_engine::lightning::util::persist::{KVStoreSync, PaginatedKVStoreSync};

        struct FailActivity {
            memory: Arc<Memory>,
        }
        impl KVStoreSync for FailActivity {
            fn read(&self, p: &str, s: &str, k: &str) -> io::Result<Vec<u8>> {
                self.memory.read(p, s, k)
            }
            fn write(&self, p: &str, s: &str, k: &str, buf: Vec<u8>) -> io::Result<()> {
                if s == crate::kv::ACTIVITY_SECONDARY {
                    return Err(io::Error::new(
                        io::ErrorKind::Other,
                        "activity write failed",
                    ));
                }
                self.memory.write(p, s, k, buf)
            }
            fn remove(&self, p: &str, s: &str, k: &str, lazy: bool) -> io::Result<()> {
                self.memory.remove(p, s, k, lazy)
            }
            fn list(&self, p: &str, s: &str) -> io::Result<Vec<String>> {
                self.memory.list(p, s)
            }
        }
        impl PaginatedKVStoreSync for FailActivity {
            fn list_paginated(
                &self,
                p: &str,
                s: &str,
                tok: Option<PageToken>,
            ) -> io::Result<PaginatedListResponse> {
                self.memory.list_paginated(p, s, tok)
            }
        }
        impl tender_ldk_engine::io::BatchKVStoreSync for FailActivity {
            fn write_batch(&self, ops: Vec<tender_ldk_engine::io::BatchOp>) -> io::Result<()> {
                if ops.iter().any(|op| {
                    matches!(
                        op,
                        tender_ldk_engine::io::BatchOp::Put {
                            secondary_namespace,
                            ..
                        } if secondary_namespace == crate::kv::ACTIVITY_SECONDARY
                    )
                }) {
                    return Err(io::Error::new(
                        io::ErrorKind::Other,
                        "activity write failed",
                    ));
                }
                self.memory.write_batch(ops)
            }
        }

        let memory = Arc::new(Memory::default());
        put(&memory, ID, encode(&send(Recorded::Negotiating)));
        // The row `begin` writes, which a closed send is only ever updated in.
        let healthy = KvStore::from_store(PaginatedKVStoreSyncWrapper(Arc::clone(&memory)));
        block_on(activity::record_onchain_send(
            &ActivityStore::new(healthy),
            ID,
            &send(Recorded::Negotiating),
            &SendView::default(),
            OnchainSendWriteMode::Upsert,
            OnchainSendFinalization::Allow,
            10,
        ))
        .unwrap();
        let kv = KvStore::from_store(PaginatedKVStoreSyncWrapper(Arc::new(FailActivity {
            memory,
        })));
        let activity = ActivityStore::new(kv.clone());
        let ldk = Ldk::with_rounds(&[confirmed(7, 6)]);

        let live_err = block_on(handle_event_with(
            &kv,
            &activity,
            &signed_event(Some(FIRST), 7),
            &ldk.oracle(),
        ))
        .unwrap_err();
        assert!(matches!(live_err, SettleError::Kv(KvError::Io { .. })));
        // Atomic batch rollback leaves the send negotiating on disk.
        assert_eq!(
            block_on(kv.onchain_send(ID)).unwrap().unwrap().recorded,
            Recorded::Negotiating
        );

        let replay_err = block_on(replay_event(
            &kv,
            &activity,
            &signed_event(Some(FIRST), 7),
            |id, query| ldk.view(id, &query, false),
        ))
        .unwrap_err();
        assert!(matches!(replay_err, SettleError::Kv(KvError::Io { .. })));
    }

    #[test]
    fn a_send_waits_for_its_own_lock_alone_and_no_lock_outlives_its_use() {
        let (memory, kv) = store();
        for byte in [1, 2] {
            put(&memory, id(byte), encode(&unsigned(byte)));
        }
        let oracle = Ldk::default().oracle();
        block_on(async {
            let held = kv.onchain_sends.lock(id(1)).await;
            let activity = ActivityStore::new(kv.clone());
            let mut own = std::pin::pin!(kv.settle_onchain_send(
                &activity,
                id(1),
                Queued::SinceTheStart,
                Observe::OutsideLoop,
                &oracle,
            ));
            tokio::select! {
                biased;
                _ = &mut own => panic!("settled under another task's lock"),
                () = tokio::task::yield_now() => {}
            }
            tokio::select! {
                biased;
                settled = kv.settle_onchain_send(&activity, id(2), Queued::SinceTheStart, Observe::OutsideLoop, &oracle) => {
                    settled.unwrap();
                }
                () = tokio::task::yield_now() => panic!("waited for another send's lock"),
            }
            drop(held);
            own.await.unwrap();
            drop(kv.onchain_sends.lock(id(3)).await);
        });
        let locks = kv.onchain_sends.locks.lock().unwrap();
        assert_eq!(locks.keys().copied().collect::<Vec<_>>(), [id(3)]);
    }

    #[test]
    fn a_request_waits_for_the_sends_lock_no_longer_than_its_patience() {
        let (memory, kv) = store();
        put(&memory, ID, encode(&send(Recorded::Negotiating)));
        let node = FakeNode::over(Ldk::with_pending(&[FIRST]));
        let wait = std::time::Duration::from_millis(1);
        block_on(async {
            let clear = |starting| {
                let patience = Patience::from_now_for_test(wait);
                kv.clear_onchain_send(
                    ActivityStore::new(kv.clone()),
                    starting,
                    ID,
                    request(),
                    node.clone(),
                    patience,
                )
            };
            let slot = SpliceSlot::default();
            let held = kv.onchain_sends.lock(ID).await;
            let cleared = clear(slot.start().await);
            let cleared = tokio::time::timeout(std::time::Duration::from_secs(10), cleared);
            let unknown = cleared.await.expect("no answer").map(drop).unwrap_err();
            assert!(matches!(
                unknown.reason(),
                OnchainSendReason::StateUnknown { waited } if *waited == wait
            ));
            drop(held);
            // A free lock is taken though the time is up.
            let patience = Patience::from_now_for_test(std::time::Duration::ZERO);
            tokio::time::sleep(wait).await;
            let request = request();
            let activity = ActivityStore::new(kv.clone());
            let in_the_way =
                kv.no_onchain_send_in_the_way(&activity, ID, &request, &node, patience);
            let in_the_way = in_the_way.await.unwrap_err();
            assert!(matches!(
                in_the_way.reason(),
                OnchainSendReason::Underway { .. }
            ));
        });
    }

    #[test]
    fn a_repair_cut_short_after_any_write_is_finished_by_the_next() {
        // Send 1 lacks a confirmed round, nothing is left of sends 2 and 3, send 4 may still
        // confirm, and send 5 has failed.
        const WRITES: usize = 3;
        let ldk = Ldk {
            rounds: vec![
                (FIRST, beaten(7, 9, SIGNED)),
                (FIRST, confirmed(9, 1)),
                (UserSpliceId(2), round(5, DEAD)),
                (UserSpliceId(4), round(3, SIGNED)),
            ],
            ..Ldk::listing(&[channel(vec![candidate(FIRST, negotiated(9))])])
        };
        let known = |byte, recorded| OnchainSend {
            recorded,
            ..unsigned(byte)
        };
        for crash_after in 0..=WRITES {
            let memory = Arc::new(Memory::default());
            let failed = Recorded::Failed(OnchainSendFailure::ChannelClosing);
            put(&memory, id(1), encode(&known(1, versions(&[7]))));
            for byte in 2..=4 {
                put(&memory, id(byte), encode(&unsigned(byte)));
            }
            put(&memory, id(5), encode(&known(5, failed.clone())));

            let cut_short = repair_by(&interleaved(&memory, crash_after), &ldk);
            assert_eq!(cut_short.is_ok(), crash_after == WRITES);

            let kv = interleaved(&memory, WRITES - crash_after);
            repair_by(&kv, &ldk).unwrap();
            for (byte, recorded) in [
                (1, versions(&[7, 9])),
                (2, interrupted()),
                (3, interrupted()),
                (4, Recorded::Negotiating),
                (5, failed),
            ] {
                assert_eq!(read(&kv, id(byte)).recorded, recorded);
            }
        }
    }

    fn any_address() -> impl Strategy<Value = Address> {
        prop_oneof![
            Just("bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080"),
            Just("bcrt1p0xlxvlhemja6c4dqv22uapctqupfhlxm9h8z3k2e72q4k9hcz7vqc8gma6"),
            Just("mipcBbFg9gMiCh81Kj8tqqdgoZub1ZJRfn"),
            Just("2MzQwSSnBHWHqSAqtTVQ6v47XtaisrJa1Vc"),
        ]
        .prop_map(address)
    }

    fn any_request() -> impl Strategy<Value = Request> {
        let amount = proptest::option::of(1..=u64::MAX / 1_000).prop_map(|sats| {
            sats.map_or(Amount::All, |sats| {
                Amount::Exact(Msat(sats * 1_000).try_into().unwrap())
            })
        });
        let custom = (100..=u64::MAX, any::<bool>()).prop_map(|(rate, below_estimate)| {
            FeeSelection::Custom(NamedRate {
                rate: SatPerKvb::new(rate).unwrap(),
                below_estimate,
            })
        });
        let fee = prop_oneof![
            custom,
            Just(FeeSelection::Priority(FeePriority::High)),
            Just(FeeSelection::Priority(FeePriority::Low)),
            Just(FeeSelection::Priority(FeePriority::Medium)),
        ];
        (any_address(), amount, fee).prop_map(|(address, amount, fee)| Request {
            address,
            amount,
            fee,
        })
    }

    fn any_fee_rate() -> impl Strategy<Value = FeeRate> {
        any::<u64>().prop_map(FeeRate::from_sat_per_kwu)
    }

    fn any_built() -> impl Strategy<Value = Built> {
        any::<(u64, u64)>().prop_map(|(amount, fee)| Built {
            amount: Sat(amount),
            fee: Sat(fee),
        })
    }

    fn any_attempt() -> impl Strategy<Value = Attempt> {
        let kind = prop_oneof![
            any::<u128>().prop_map(|splice| AttemptKind::SpliceOut(UserSpliceId(splice))),
            (0..u32::MAX).prop_map(|version| AttemptKind::Direct { version }),
        ];
        (any_fee_rate(), kind, proptest::option::of(any_built())).prop_map(
            |(estimate, kind, built)| Attempt {
                estimate,
                kind,
                built,
            },
        )
    }

    fn any_version() -> impl Strategy<Value = SignedVersion> {
        let cost = (any::<u64>(), any_fee_rate()).prop_map(|(fee, rate)| Cost {
            fee: Sat(fee),
            rate,
        });
        (0..=8_u8, proptest::option::of(cost)).prop_map(|(byte, cost)| SignedVersion {
            txid: txid(byte),
            cost,
        })
    }

    fn any_failure() -> impl Strategy<Value = OnchainSendFailure> {
        proptest::sample::select(OnchainSendFailure::EVERY.to_vec())
    }

    fn any_recorded() -> impl Strategy<Value = Recorded> {
        prop_oneof![
            any_failure().prop_map(Recorded::Failed),
            Just(Recorded::Negotiating),
            (
                any_version(),
                proptest::collection::vec(any_version(), 0..4),
                proptest::collection::vec(any::<u128>().prop_map(UserSpliceId), 0..4),
            )
                .prop_map(|(first, later, bump_splices)| {
                    Recorded::Signed(SignedRecord {
                        versions: Versions { first, later },
                        bump_splices,
                        pending_direct_bump: None,
                        latest_direct_bump: None,
                    })
                }),
        ]
    }

    fn any_send() -> impl Strategy<Value = OnchainSend> {
        let replaced = proptest::collection::vec(any::<u128>().prop_map(UserSpliceId), 0..4);
        (
            any_request(),
            any_attempt(),
            0..=4_u32,
            replaced,
            any_recorded(),
        )
            .prop_map(
                |(request, mut attempt, extra_direct, mut replaced, mut recorded)| {
                    let next_direct_version = match attempt.kind {
                        AttemptKind::Direct { version } => {
                            if !matches!(recorded, Recorded::Signed(_)) {
                                attempt.built = None;
                            }
                            if let Recorded::Signed(signed) = &mut recorded
                                && !signed.bump_splices.is_empty()
                                && replaced.is_empty()
                            {
                                replaced.push(FIRST);
                            }
                            version.saturating_add(1).max(extra_direct)
                        }
                        AttemptKind::SpliceOut(_) => extra_direct,
                    };
                    OnchainSend {
                        request,
                        attempt,
                        next_direct_version,
                        replaced,
                        recorded,
                    }
                },
            )
    }

    /// A change the wallet can make to a record.
    #[derive(Clone, Debug)]
    enum Step {
        Begin(Request, Attempt, Splices),
        Built(UserSpliceId, Built),
        Settle(Splices, Option<Ended>),
        Sign(UserSpliceId, SignedVersion, Splices),
    }

    fn any_splice() -> impl Strategy<Value = UserSpliceId> {
        (1..=4_u128).prop_map(UserSpliceId)
    }

    fn any_ended() -> impl Strategy<Value = Ended> {
        (any_splice(), any_failure()).prop_map(|(user_splice_id, why)| Ended {
            user_splice_id,
            why,
        })
    }

    fn any_round() -> impl Strategy<Value = SpliceOutRound> {
        (0..=8_u8, 0..5_usize).prop_map(|(byte, at)| {
            [
                round(byte, DEAD),
                round(byte, UNDECIDED),
                round(byte, SIGNED),
                beaten(byte, 99, SIGNED),
                confirmed(byte, 1),
            ][at]
                .clone()
        })
    }

    fn any_splices() -> impl Strategy<Value = Splices> {
        (
            proptest::collection::vec(any_splice(), 0..2),
            proptest::collection::vec(any_round(), 0..3),
        )
            .prop_map(|(pending, rounds)| Splices {
                pending,
                rounds,
                ..Splices::default()
            })
    }

    /// How far LDK is with an attempt.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum Stage {
        /// Dropped in memory before LDK persists the drop or queues `SpliceNegotiationFailed`.
        Dropping,
        Gone,
        Live,
        /// Persisted as ended, and LDK still has the report queued.
        Reported,
    }

    /// What LDK loses in a crash, back to when it last wrote it.
    #[derive(Clone, Debug)]
    struct ModelLdk {
        attempts: Vec<(UserSpliceId, Stage)>,
        /// The funding of the channel a new round would spend.
        funding: usize,
        is_closed: bool,
    }

    impl ModelLdk {
        fn stage(&self, splice: UserSpliceId) -> Stage {
            let known = self.attempts.iter().find(|(known, _)| *known == splice);
            known.map_or(Stage::Gone, |(_, stage)| *stage)
        }

        fn set(&mut self, splice: UserSpliceId, stage: Stage) {
            self.attempts.retain(|(known, _)| *known != splice);
            self.attempts.push((splice, stage));
        }

        /// The attempts that `from` holds for, now at `to`.
        fn advance(&mut self, from: Stage, to: Stage) -> Vec<UserSpliceId> {
            let mut moved = Vec::new();
            for (splice, stage) in &mut self.attempts {
                if *stage == from {
                    *stage = to;
                    moved.push(*splice);
                }
            }
            moved
        }
    }

    /// A funding output of the wallet's channel, or of one it opened after a close.
    #[derive(Clone, Debug, Default)]
    struct Funding {
        /// The transaction that spends it: a round's, or another.
        spent_by: Option<u8>,
        is_deep: bool,
        /// A splice that spends it has locked, so LDK is on the next one.
        is_superseded: bool,
    }

    #[derive(Clone, Debug)]
    struct ModelRound {
        splice: UserSpliceId,
        txid: u8,
        funding: usize,
        /// Our signatures left.
        is_signed: bool,
    }

    /// A send with its LDK, LDK Node and chain. What was paid and what can still be is told from what
    /// each of them did, and from the model's own list of attempts, never from the wallet's record.
    struct World {
        kv: KvStore,
        /// Every attempt that began.
        begun: Vec<UserSpliceId>,
        ldk: ModelLdk,
        written: ModelLdk,
        fundings: Vec<Funding>,
        /// LDK Node's record of the rounds, and its queue, which a crash keeps.
        rounds: Vec<ModelRound>,
        events: VecDeque<Event>,
        /// Whether the wallet may have learned of a signed round, which it never forgets.
        was_signed: bool,
        /// Whether the send read as `Failed` since the latest attempt began.
        was_shown_failed: bool,
    }

    impl World {
        const DEEP: u32 = 100;
        const SHALLOW: u32 = 105;
        const BEST: u32 = 105;

        fn new() -> Self {
            let (_, kv) = store();
            let ldk = ModelLdk {
                attempts: Vec::new(),
                funding: 0,
                is_closed: false,
            };
            let mut world = Self {
                kv,
                begun: Vec::new(),
                written: ldk.clone(),
                ldk,
                fundings: vec![Funding::default()],
                rounds: Vec::new(),
                events: VecDeque::new(),
                was_signed: false,
                was_shown_failed: false,
            };
            world.request(Outcome::Taken, request());
            assert_eq!(world.ldk.attempts, [(world.begun[0], Stage::Live)]);
            world
        }

        fn is_paid_by(&self, round: &ModelRound) -> bool {
            self.fundings[round.funding].spent_by == Some(round.txid)
        }

        fn payments(&self) -> Vec<u8> {
            let paying = self.rounds.iter().filter(|round| self.is_paid_by(round));
            paying.map(|round| round.txid).collect()
        }

        fn is_paid_for_good(&self) -> bool {
            let paying = self.rounds.iter().find(|round| self.is_paid_by(round));
            paying.is_some_and(|round| self.fundings[round.funding].is_deep)
        }

        /// Whether a signed round has paid or still can, a reorg of a shallow spend included.
        fn may_be_out(&self) -> bool {
            self.rounds.iter().any(|round| {
                self.is_paid_by(round) || round.is_signed && !self.fundings[round.funding].is_deep
            })
        }

        fn may_pay(&self) -> bool {
            let is_live = |splice: &UserSpliceId| {
                (!self.ldk.is_closed && self.ldk.stage(*splice) == Stage::Live)
                    || (!self.written.is_closed && self.written.stage(*splice) == Stage::Live)
            };
            self.may_be_out() || self.begun.iter().any(is_live)
        }

        /// What LDK and LDK Node answer.
        fn answer(&self) -> Ldk {
            let seen = |round: &ModelRound| {
                let funding = &self.fundings[round.funding];
                let is_tracked = self.ldk.stage(round.splice) == Stage::Live
                    && round.funding == self.ldk.funding;
                let height = if funding.is_deep {
                    Self::DEEP
                } else {
                    Self::SHALLOW
                };
                let status = match funding.spent_by {
                    None => SpliceTxStatus::Unconfirmed,
                    Some(by) if by == round.txid => SpliceTxStatus::Confirmed {
                        height,
                        block_hash: BlockHash::all_zeros(),
                        confirmations: Self::BEST + 1 - height,
                    },
                    Some(by) => SpliceTxStatus::Conflicted {
                        by: txid(by),
                        height,
                    },
                };
                let state = if self.is_paid_by(round) {
                    SIGNED
                } else if funding.is_deep {
                    DEAD
                } else if round.is_signed {
                    SIGNED
                } else if is_tracked || funding.is_superseded {
                    UNDECIDED
                } else {
                    DEAD
                };
                let round_seen = SpliceOutRound {
                    txid: txid(round.txid),
                    status,
                    state,
                };
                (round.splice, round_seen)
            };
            let candidates: Vec<_> = self
                .ldk
                .attempts
                .iter()
                .filter(|(_, stage)| *stage == Stage::Live)
                .map(|(splice, _)| candidate(*splice, SpliceCandidateStatus::WaitingOnQuiescence))
                .collect();
            let channels = if self.ldk.is_closed {
                Vec::new()
            } else {
                vec![channel(candidates)]
            };
            let attempts = self.ldk.attempts.iter();
            Ldk {
                best_height: Self::BEST,
                channels,
                pending: attempts
                    .filter(|(_, stage)| matches!(stage, Stage::Live | Stage::Reported))
                    .map(|(splice, _)| *splice)
                    .collect(),
                rounds: self.rounds.iter().map(seen).collect(),
                ..Ldk::default()
            }
        }

        fn deliver(&mut self) {
            if let Some(event) = self.events.pop_front() {
                hear(&self.kv, &self.answer(), &event).unwrap();
            }
        }

        fn fail(&mut self, splices: Vec<UserSpliceId>) {
            // LDK Node 66690f5 persists SpliceNegotiationFailed before delivering it.
            for splice in &splices {
                if self.written.stage(*splice) != Stage::Gone {
                    self.written.set(*splice, Stage::Reported);
                }
            }
            self.events.extend(splices.into_iter().map(failed_event));
        }

        /// LDK closes the channel in memory, dropping live splices before persisting and queuing.
        fn close(&mut self) {
            self.ldk.is_closed = true;
            self.ldk.advance(Stage::Live, Stage::Dropping);
        }

        fn crash(&mut self) {
            self.ldk = self.written.clone();
            self.kv.onchain_sends = Sends::default();
            let answer = self.answer();
            for event in std::mem::take(&mut self.events) {
                block_on(replay_event(
                    &self.kv,
                    &ActivityStore::new(self.kv.clone()),
                    &event,
                    |id, query| answer.view(id, &query, answer.fail_stopped),
                ))
                .unwrap();
            }
            repair_by(&self.kv, &answer).unwrap();
            // LDK reports again what it had queued, and finds a close that is on chain.
            let queued: Vec<_> = self
                .begun
                .iter()
                .copied()
                .filter(|splice| self.ldk.stage(*splice) == Stage::Reported)
                .collect();
            self.fail(queued);
            if self.ldk.is_closed {
                let ended = self.ldk.advance(Stage::Live, Stage::Reported);
                self.fail(ended);
            }
        }

        fn spend(&mut self, funding: usize, by: u8) {
            self.fundings[funding].spent_by = Some(by);
            self.events.push_back(status_event());
        }

        /// The channel goes on from the splice `by`, which LDK learns from the chain.
        fn lock(&mut self, funding: usize) {
            self.fundings[funding].is_superseded = true;
            self.fundings.push(Funding::default());
            let next = self.fundings.len() - 1;
            for ldk in [&mut self.ldk, &mut self.written] {
                ldk.funding = next;
            }
            self.events.push_back(channel_ready_event());
        }

        fn node(&self) -> FakeNode {
            FakeNode::over(self.answer())
        }

        /// The client asks for the send, by the way every surface takes.
        fn request(&mut self, outcome: Outcome, request: Request) {
            let may_pay = self.may_pay();
            let node = self.node();
            node.set(|fake| {
                fake.answer = match outcome {
                    Outcome::Lost { is_taken: false } => Answer::Panics,
                    Outcome::Lost { is_taken: true } => Answer::TakesAndPanics,
                    Outcome::Refused => Answer::Refuses(NodeError::ChannelSplicingFailed),
                    Outcome::Taken => Answer::Takes,
                };
            });
            let made = block_on(make(&self.kv, &node, ID, request));
            for (_, splice) in node.asked() {
                assert!(
                    !may_pay,
                    "LDK is asked while the send may be paid: {made:?}"
                );
                self.begun.push(splice);
                self.was_shown_failed = false;
                if matches!(outcome, Outcome::Lost { is_taken: true } | Outcome::Taken) {
                    self.ldk.set(splice, Stage::Live);
                }
            }
        }

        /// A foreign transaction's txid; rounds count up from 0.
        fn foreign(&self) -> u8 {
            200 + u8::try_from(self.fundings.len()).unwrap()
        }

        fn deepen(&mut self, at: usize) {
            let funding = &mut self.fundings[at];
            if funding.spent_by.is_some() && !funding.is_deep {
                funding.is_deep = true;
                self.events.push_back(status_event());
            }
        }

        /// Every move there is now, as often as its weight.
        fn moves(&self) -> Vec<Move> {
            const FUNDINGS: usize = 5;
            let at = self.ldk.funding;
            let is_at = |stage: Stage| self.ldk.attempts.iter().any(|(_, at)| *at == stage);
            let is_open = !self.ldk.is_closed && self.fundings[at].spent_by.is_none();
            let has_room = self.fundings.len() < FUNDINGS;
            let rounds_here = self.rounds.iter().filter(|round| round.funding == at);
            let may_retry = may_retry(&self.kv, &self.answer());
            let lost = |is_taken| Move::Requests(Outcome::Lost { is_taken });
            let once = [
                (1, true, Move::Crash),
                (1, true, Move::Writes),
                (6, !self.events.is_empty(), Move::Deliver),
                (3, is_at(Stage::Reported), Move::Drain),
                (2, is_at(Stage::Live), Move::DropsInMemory),
                (3, is_at(Stage::Live) || is_at(Stage::Dropping), Move::Fails),
                (1, !self.ldk.is_closed, Move::Closes),
                (1, is_open && has_room, Move::LspSpliceLocks),
                (4, self.ldk.is_closed && has_room, Move::OpensChannel),
                (1, may_retry, lost(false)),
                (1, may_retry, lost(true)),
                (1, may_retry, Move::Requests(Outcome::Refused)),
                (5, may_retry, Move::Requests(Outcome::Taken)),
                // Repeated at any time, as by a client that lost the answer.
                (1, true, Move::Requests(Outcome::Taken)),
                (1, true, Move::RequestsOther),
            ];
            let may_start = is_open && rounds_here.count() < 4;
            let attempts = self.ldk.attempts.iter().enumerate();
            let of_attempts = attempts.map(|(place, (_, stage))| {
                let is_live = *stage == Stage::Live;
                (3, may_start && is_live, Move::Starts(place))
            });
            let of_rounds = self.rounds.iter().enumerate().flat_map(|(place, round)| {
                let is_unspent = self.fundings[round.funding].spent_by.is_none();
                let is_live = self.ldk.stage(round.splice) == Stage::Live;
                [
                    (2, round.is_signed && is_unspent, Move::Confirms(place)),
                    (1, round.is_signed, Move::ReportsSigned(place)),
                    (
                        4,
                        !round.is_signed && is_live && is_open && round.funding == at,
                        Move::Signs(place),
                    ),
                ]
            });
            let of_fundings = self
                .fundings
                .iter()
                .enumerate()
                .flat_map(|(place, funding)| {
                    let is_spent = funding.spent_by.is_some();
                    [
                        (2, is_spent && !funding.is_deep, Move::Deepens(place)),
                        (1, !is_spent, Move::LspCloses(place)),
                    ]
                });
            once.into_iter()
                .chain(of_attempts)
                .chain(of_rounds)
                .chain(of_fundings)
                .filter(|(_, is_there, _)| *is_there)
                .flat_map(|(weight, _, moved)| std::iter::repeat_n(moved, weight))
                .collect()
        }

        fn lsp_splice_locks(&mut self) {
            let at = self.ldk.funding;
            self.spend(at, self.foreign());
            // Without fee bumps, promotion drops any attempt with a round on `at` (silently if
            // signed, by failure if unsigned); only a queued attempt without a round carries over.
            let mut unsigned_failed = Vec::new();
            let live_splices: Vec<_> = self
                .ldk
                .attempts
                .iter()
                .filter(|(_, stage)| matches!(stage, Stage::Live | Stage::Dropping))
                .map(|(splice, _)| *splice)
                .collect();
            for splice in live_splices {
                let on_at: Vec<_> = self
                    .rounds
                    .iter()
                    .filter(|round| round.funding == at && round.splice == splice)
                    .collect();
                if on_at.is_empty() {
                    continue;
                }
                if on_at.iter().any(|round| round.is_signed) {
                    self.ldk.set(splice, Stage::Gone);
                    self.written.set(splice, Stage::Gone);
                } else {
                    self.ldk.set(splice, Stage::Reported);
                    unsigned_failed.push(splice);
                }
            }
            self.fail(unsigned_failed);
            self.lock(at);
        }

        fn make(&mut self, moved: Move) {
            match moved {
                Move::Closes => self.close(),
                Move::Confirms(at) => {
                    let round = self.rounds[at].clone();
                    self.was_signed = true;
                    self.spend(round.funding, round.txid);
                    if self.ldk.funding == round.funding && !self.ldk.is_closed {
                        self.ldk.set(round.splice, Stage::Gone);
                        self.written.set(round.splice, Stage::Gone);
                        self.lock(round.funding);
                    }
                }
                Move::Crash => self.crash(),
                Move::Deepens(at) => self.deepen(at),
                Move::Deliver => self.deliver(),
                Move::Drain => {
                    self.ldk.advance(Stage::Reported, Stage::Gone);
                }
                Move::DropsInMemory => {
                    self.ldk.advance(Stage::Live, Stage::Dropping);
                }
                Move::Fails => {
                    let mut ended = self.ldk.advance(Stage::Live, Stage::Reported);
                    ended.extend(self.ldk.advance(Stage::Dropping, Stage::Reported));
                    self.fail(ended);
                }
                Move::LspCloses(at) => {
                    self.spend(at, self.foreign());
                    if self.written.funding == at {
                        self.written.is_closed = true;
                    }
                    if self.ldk.funding == at && !self.ldk.is_closed {
                        self.close();
                    }
                }
                Move::LspSpliceLocks => self.lsp_splice_locks(),
                Move::OpensChannel => {
                    self.fundings.push(Funding::default());
                    self.ldk.funding = self.fundings.len() - 1;
                    self.ldk.is_closed = false;
                    // A new channel is usable only once LDK has written it.
                    self.written = self.ldk.clone();
                }
                Move::ReportsSigned(at) => {
                    let round = &self.rounds[at];
                    self.was_signed = true;
                    let event = signed_event(Some(round.splice), round.txid);
                    self.events.push_back(event);
                }
                Move::Requests(outcome) => self.request(outcome, request()),
                Move::RequestsOther => {
                    let other = Request {
                        fee: FeeSelection::Custom(named(3, false)),
                        ..request()
                    };
                    self.request(Outcome::Taken, other);
                }
                Move::Signs(at) => {
                    // LDK sends the signatures only once it has written its state.
                    self.written = self.ldk.clone();
                    self.rounds[at].is_signed = true;
                }
                Move::Starts(at) => self.rounds.push(ModelRound {
                    splice: self.ldk.attempts[at].0,
                    txid: u8::try_from(self.rounds.len()).unwrap(),
                    funding: self.ldk.funding,
                    is_signed: false,
                }),
                Move::Writes => {
                    // Only persist states that are not mid-drop.
                    self.written.funding = self.ldk.funding;
                    self.written.is_closed = self.ldk.is_closed;
                    for (splice, stage) in &self.ldk.attempts {
                        if *stage != Stage::Dropping {
                            self.written.set(*splice, *stage);
                        }
                    }
                }
            }
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum Outcome {
        /// The wallet does not learn whether LDK took the splice.
        Lost {
            is_taken: bool,
        },
        Refused,
        Taken,
    }

    /// What LDK, LDK Node, the LSP, the chain or the user does next; each `usize` is the place of an
    /// attempt, a round or a funding.
    #[derive(Clone, Copy, Debug)]
    enum Move {
        Closes,
        Confirms(usize),
        Crash,
        /// A spend of a funding is six blocks deep.
        Deepens(usize),
        Deliver,
        Drain,
        DropsInMemory,
        Fails,
        LspCloses(usize),
        LspSpliceLocks,
        OpensChannel,
        ReportsSigned(usize),
        /// The client asks for the send, again.
        Requests(Outcome),
        /// At another fee rate.
        RequestsOther,
        Signs(usize),
        /// A round, the first of an attempt, a bump or the LSP's, is on LDK Node's record.
        Starts(usize),
        Writes,
    }

    #[test]
    fn a_retry_the_wallet_refuses_would_have_paid_twice() {
        // Drop-before-event gap: LDK drops in memory before writing or queuing the failure, then
        // crashes and brings the live attempt back.
        let drop_gap = [
            Move::Writes,
            Move::DropsInMemory,
            Move::Crash,
            Move::Starts(0),
            Move::Signs(0),
            Move::Closes,
            Move::Fails,
            Move::Deliver,
            Move::Drain,
            Move::OpensChannel,
        ];
        let mut world = World::new();
        for moved in drop_gap {
            world.make(moved);
        }
        assert!(matches!(
            read(&world.kv, ID).recorded,
            Recorded::Negotiating
        ));
        assert!(!may_retry(&world.kv, &world.answer()));
        let refused = world.begun.clone();
        world.make(Move::Requests(Outcome::Taken));
        assert_eq!(world.begun, refused);

        // As if the wallet had ignored the live round and retried anyway.
        let (memory, kv) = store();
        let mut failed_copy = read(&world.kv, ID);
        failed_copy.recorded = interrupted();
        put(&memory, ID, encode(&failed_copy));
        let splice = begin(&kv, &Ldk::default(), request()).unwrap();
        world.ldk.set(splice, Stage::Live);
        for moved in [
            Move::Starts(1),
            Move::Signs(1),
            Move::Confirms(0),
            Move::Confirms(1),
        ] {
            world.make(moved);
        }
        assert_eq!(world.payments(), [0, 1]);
    }

    #[test]
    fn a_late_signature_of_a_deeply_beaten_round_turns_a_failed_send_conflicted() {
        let mut world = World::new();
        for moved in [
            Move::Starts(0),
            Move::Signs(0),
            Move::ReportsSigned(0),
            Move::LspCloses(0),
            Move::Deepens(0),
            Move::RequestsOther,
        ] {
            world.make(moved);
        }
        assert!(matches!(
            shown(&world.kv, &world.answer()),
            Shown::Failed(_)
        ));
        assert!(!world.may_pay());

        world.make(Move::Deliver);
        assert!(matches!(
            shown(&world.kv, &world.answer()),
            Shown::Signed(signed) if signed.state == SignedState::Conflicted
        ));
        assert!(!world.may_pay());
        assert!(!may_retry(&world.kv, &world.answer()));
    }

    #[test]
    fn a_failed_first_write_is_removed_from_open_on_settle_whether_kept_or_not() {
        for keeps_failed in [false, true] {
            let memory = Arc::new(Memory::default());
            let kv = if keeps_failed {
                keeping_failed(&memory, 0)
            } else {
                interleaved(&memory, 0)
            };
            let node = FakeNode::over(Ldk {
                channels: vec![usable_channel()],
                ..Ldk::default()
            });
            let err = block_on(make(&kv, &node, ID, request())).unwrap_err();
            assert!(matches!(err.reason(), OnchainSendReason::Unrecorded(_)));
            assert_eq!(kv.onchain_sends.open(), [ID]);

            let mut ok_kv = interleaved(&memory, usize::MAX);
            ok_kv.onchain_sends = kv.onchain_sends.clone();
            hear(&ok_kv, &Ldk::default(), &status_event()).unwrap();
            assert_eq!(ok_kv.onchain_sends.open(), []);
            assert_eq!(
                block_on(ok_kv.onchain_send(ID)).unwrap().is_some(),
                keeps_failed
            );
        }
    }

    fn any_step() -> impl Strategy<Value = Step> {
        prop_oneof![
            (
                prop_oneof![any_request(), Just(request())],
                any_splice(),
                any_splices()
            )
                .prop_map(|(request, splice, splices)| Step::Begin(
                    request,
                    attempt(splice),
                    splices
                )),
            (any_splice(), any_built()).prop_map(|(splice, built)| Step::Built(splice, built)),
            (any_splices(), proptest::option::of(any_ended()))
                .prop_map(|(splices, ended)| Step::Settle(splices, ended)),
            (any_splice(), any_version(), any_splices())
                .prop_map(|(splice, version, splices)| Step::Sign(splice, version, splices)),
        ]
    }

    fn signed(send: &OnchainSend) -> Vec<SignedVersion> {
        match &send.recorded {
            Recorded::Failed(_) | Recorded::Negotiating => Vec::new(),
            Recorded::Signed(signed) => signed.versions.iter().copied().collect(),
        }
    }

    fn sync_event() -> Event {
        Event::OnchainWalletSynced {
            txids: Vec::new(),
            tip_height: 100,
            txs: Vec::new(),
        }
    }

    #[test]
    fn startup_repair_seeds_signed_sends_and_raises_nothing() {
        let (memory, kv) = store();
        let confirming_id = OnchainSendId([0x11; 32]);
        let confirmed_id = OnchainSendId([0x22; 32]);
        let conflicted_id = OnchainSendId([0x33; 32]);
        let orphaned_id = OnchainSendId([0x44; 32]);
        let already_failed_id = OnchainSendId([0x55; 32]);

        let with_splice = |splice, recorded| OnchainSend {
            attempt: attempt(UserSpliceId(splice)),
            ..send(recorded)
        };
        put(
            &memory,
            confirming_id,
            encode(&with_splice(1, versions(&[1]))),
        );
        put(
            &memory,
            confirmed_id,
            encode(&with_splice(2, versions(&[2]))),
        );
        put(
            &memory,
            conflicted_id,
            encode(&with_splice(3, versions(&[3]))),
        );
        put(
            &memory,
            orphaned_id,
            encode(&with_splice(4, Recorded::Negotiating)),
        );
        put(
            &memory,
            already_failed_id,
            encode(&with_splice(
                5,
                Recorded::Failed(OnchainSendFailure::PeerDisconnected),
            )),
        );

        let initial = Ldk {
            best_height: 100,
            rounds: vec![
                (UserSpliceId(1), round(1, SIGNED)),
                (UserSpliceId(2), confirmed(2, 2)),
                (UserSpliceId(3), beaten(3, 99, DEAD)),
            ],
            ..Ldk::default()
        };
        repair_by(&kv, &initial).unwrap();
        assert_eq!(read(&kv, orphaned_id).recorded, interrupted());
        assert_eq!(hear(&kv, &initial, &status_event()).unwrap(), vec![]);

        let moved = Ldk {
            best_height: 105,
            rounds: vec![
                (UserSpliceId(1), confirmed(1, 1)),
                (UserSpliceId(2), round(2, SIGNED)),
                (UserSpliceId(3), beaten(3, 99, DEAD)),
            ],
            ..Ldk::default()
        };
        let mut events = hear(&kv, &moved, &status_event()).unwrap();
        events.sort_by_key(|event| match event {
            OnchainSendEvent::BumpFailed { id, .. }
            | OnchainSendEvent::Confirmed { id, .. }
            | OnchainSendEvent::Confirming { id, .. }
            | OnchainSendEvent::Conflicted { id, .. }
            | OnchainSendEvent::Failed { id, .. } => id.0,
        });
        assert_eq!(
            events,
            vec![
                OnchainSendEvent::Confirmed {
                    id: confirming_id,
                    txid: txid(1),
                },
                OnchainSendEvent::Confirming {
                    id: confirmed_id,
                    txid: txid(2),
                },
            ]
        );
        assert!(!kv.onchain_sends.open().contains(&conflicted_id));
    }

    #[test]
    fn live_signed_send_emits_on_phase_changes_including_reorg_and_sync() {
        let (memory, kv) = store();
        put(&memory, ID, encode(&send(Recorded::Negotiating)));
        let ldk_unconfirmed = Ldk::with_rounds(&[round(1, SIGNED)]);
        repair_by(&kv, &Ldk::with_pending(&[FIRST])).unwrap();

        assert_eq!(
            hear(&kv, &ldk_unconfirmed, &signed_event(Some(FIRST), 1)).unwrap(),
            vec![OnchainSendEvent::Confirming {
                id: ID,
                txid: txid(1)
            }]
        );
        let bumped = Ldk::with_rounds(&[round(1, SIGNED), round(2, SIGNED)]);
        assert_eq!(
            hear(&kv, &bumped, &signed_event(Some(FIRST), 2)).unwrap(),
            vec![OnchainSendEvent::Confirming {
                id: ID,
                txid: txid(2)
            }]
        );
        let one_conf = Ldk::with_rounds(&[round(1, SIGNED), confirmed(2, 1)]);
        assert_eq!(
            hear(&kv, &one_conf, &sync_event()).unwrap(),
            vec![OnchainSendEvent::Confirmed {
                id: ID,
                txid: txid(2)
            }]
        );
        let two_conf = Ldk::with_rounds(&[round(1, SIGNED), confirmed(2, 2)]);
        assert_eq!(hear(&kv, &two_conf, &sync_event()).unwrap(), vec![]);
        assert_eq!(
            hear(&kv, &bumped, &status_event()).unwrap(),
            vec![OnchainSendEvent::Confirming {
                id: ID,
                txid: txid(2)
            }]
        );
        let conflicted = Ldk {
            best_height: 100,
            rounds: vec![(FIRST, beaten(1, 9, DEAD)), (FIRST, beaten(2, 9, DEAD))],
            ..Ldk::default()
        };
        assert_eq!(
            hear(&kv, &conflicted, &status_event()).unwrap(),
            vec![OnchainSendEvent::Conflicted {
                id: ID,
                txid: txid(2)
            }]
        );
        let deep = Ldk {
            best_height: 105,
            ..conflicted
        };
        assert_eq!(hear(&kv, &deep, &status_event()).unwrap(), vec![]);
        assert_eq!(kv.onchain_sends.open(), Vec::<OnchainSendId>::new());
    }

    #[test]
    fn earlier_rbf_version_confirming_reports_and_emits_that_version() {
        let (memory, kv) = store();
        put(&memory, ID, encode(&send(Recorded::Negotiating)));
        repair_by(&kv, &Ldk::with_pending(&[FIRST])).unwrap();

        let v1 = Ldk {
            channels: vec![channel(vec![candidate(FIRST, negotiated(1))])],
            rounds: vec![(FIRST, round(1, SIGNED))],
            ..Ldk::default()
        };
        assert_eq!(
            hear(&kv, &v1, &signed_event(Some(FIRST), 1)).unwrap(),
            vec![OnchainSendEvent::Confirming {
                id: ID,
                txid: txid(1)
            }]
        );
        let v1_and_v2 = Ldk {
            channels: vec![channel(vec![
                candidate(FIRST, negotiated(1)),
                candidate(FIRST, negotiated(2)),
            ])],
            rounds: vec![(FIRST, round(1, SIGNED)), (FIRST, round(2, SIGNED))],
            ..Ldk::default()
        };
        assert_eq!(
            hear(&kv, &v1_and_v2, &signed_event(Some(FIRST), 2)).unwrap(),
            vec![OnchainSendEvent::Confirming {
                id: ID,
                txid: txid(2)
            }]
        );
        assert_eq!(read(&kv, ID).recorded, versions(&[1, 2]));

        let earlier_won = Ldk {
            best_height: 100,
            rounds: vec![(FIRST, confirmed(1, 1)), (FIRST, beaten(2, 1, DEAD))],
            ..Ldk::default()
        };
        assert_eq!(
            hear(&kv, &earlier_won, &status_event()).unwrap(),
            vec![OnchainSendEvent::Confirmed {
                id: ID,
                txid: txid(1)
            }]
        );
        assert_eq!(hear(&kv, &earlier_won, &status_event()).unwrap(), vec![]);
        assert_eq!(
            shown(&kv, &earlier_won),
            shown_as(confirmed_at(1), version(1))
        );
    }

    #[test]
    fn negotiation_failure_emits_failed_once_even_while_pending_and_late_signature_overrides() {
        let (memory, kv) = store();
        put(&memory, ID, encode(&send(Recorded::Negotiating)));
        repair_by(&kv, &Ldk::with_pending(&[FIRST])).unwrap();

        assert_eq!(
            hear(&kv, &Ldk::with_pending(&[FIRST]), &failed_event(FIRST)).unwrap(),
            vec![OnchainSendEvent::Failed {
                id: ID,
                reason: OnchainSendFailure::PeerDisconnected,
            }]
        );
        assert_eq!(
            hear(&kv, &Ldk::default(), &channel_ready_event()).unwrap(),
            vec![]
        );
        assert_eq!(kv.onchain_sends.open(), Vec::<OnchainSendId>::new());

        let late_losing = Ldk {
            best_height: 105,
            rounds: vec![(FIRST, beaten(7, 9, DEAD))],
            ..Ldk::default()
        };
        assert_eq!(
            hear(&kv, &late_losing, &signed_event(Some(FIRST), 7)).unwrap(),
            vec![OnchainSendEvent::Conflicted {
                id: ID,
                txid: txid(7)
            }]
        );
    }

    #[test]
    fn outside_loop_settlement_emits_failed_and_keeps_signed_send_open_for_loop() {
        let (memory, kv) = store();
        let mut outside = kv.onchain_sends.attach_events();
        let failed_id = OnchainSendId([0xaa; 32]);
        let signed_id = OnchainSendId([0xbb; 32]);
        put(&memory, failed_id, encode(&send(Recorded::Negotiating)));
        put(
            &memory,
            signed_id,
            encode(&OnchainSend {
                attempt: attempt(SECOND),
                ..send(versions(&[2]))
            }),
        );
        let at_start = Ldk {
            pending: vec![FIRST],
            rounds: vec![(SECOND, round(2, SIGNED))],
            ..Ldk::default()
        };
        repair_by(&kv, &at_start).unwrap();

        let live_round = Ldk {
            pending: vec![FIRST],
            rounds: vec![(FIRST, round(1, SIGNED)), (SECOND, round(2, SIGNED))],
            ..Ldk::default()
        };
        assert_eq!(
            hear(&kv, &live_round, &failed_event(FIRST)).unwrap(),
            vec![OnchainSendEvent::Confirming {
                id: failed_id,
                txid: txid(1),
            }]
        );

        let now = Ldk {
            best_height: 106,
            rounds: vec![(FIRST, beaten(1, 9, DEAD)), (SECOND, confirmed(2, 6))],
            ..Ldk::default()
        };
        let remaining = block_on(kv.settle_other_negotiating_onchain_sends(
            &ActivityStore::new(kv.clone()),
            None,
            &now.oracle(),
        ))
        .unwrap();
        assert_eq!(remaining, Vec::<UserSpliceId>::new());
        assert_eq!(
            outside.try_recv(),
            Ok(OnchainSendEvent::Failed {
                id: failed_id,
                reason: OnchainSendFailure::PeerDisconnected,
            })
        );
        let node = FakeNode::over(now.clone());
        let check = block_on(kv.no_onchain_send_in_the_way(
            &ActivityStore::new(kv.clone()),
            signed_id,
            &request(),
            &node,
            patience(),
        ));
        assert!(check.is_err());
        assert!(kv.onchain_sends.open().contains(&signed_id));

        assert_eq!(
            hear(&kv, &now, &status_event()).unwrap(),
            vec![OnchainSendEvent::Confirmed {
                id: signed_id,
                txid: txid(2),
            }]
        );
        assert_eq!(kv.onchain_sends.open(), Vec::<OnchainSendId>::new());
    }

    #[test]
    fn retry_clears_seen_so_new_attempt_emits_confirming() {
        let (memory, kv) = store();
        put(&memory, ID, encode(&send(Recorded::Negotiating)));
        repair_by(&kv, &Ldk::with_pending(&[FIRST])).unwrap();

        let unstored = Ldk {
            pending: vec![FIRST],
            rounds: vec![(FIRST, round(1, SIGNED))],
            ..Ldk::default()
        };
        assert_eq!(
            hear(&kv, &unstored, &status_event()).unwrap(),
            vec![OnchainSendEvent::Confirming {
                id: ID,
                txid: txid(1)
            }]
        );
        assert_eq!(
            hear(&kv, &Ldk::default(), &failed_event(FIRST)).unwrap(),
            vec![OnchainSendEvent::Failed {
                id: ID,
                reason: OnchainSendFailure::PeerDisconnected,
            }]
        );
        let second = block_on(begin_by(&kv, &Ldk::default(), ID, request(), ESTIMATE)).unwrap();
        let ldk_second = Ldk {
            rounds: vec![(second, round(2, SIGNED))],
            ..Ldk::default()
        };
        assert_eq!(
            hear(&kv, &ldk_second, &signed_event(Some(second), 2)).unwrap(),
            vec![OnchainSendEvent::Confirming {
                id: ID,
                txid: txid(2)
            }]
        );
    }

    #[test]
    fn closed_signed_send_ignores_late_losing_signature_without_duplicate_confirmed() {
        let (memory, kv) = store();
        put(&memory, ID, encode(&send(versions(&[1]))));
        let six_conf = Ldk {
            best_height: 106,
            rounds: vec![(FIRST, confirmed(1, 6))],
            ..Ldk::default()
        };
        repair_by(&kv, &six_conf).unwrap();
        assert_eq!(kv.onchain_sends.open(), Vec::<OnchainSendId>::new());

        let with_undecided_loser = Ldk {
            best_height: 106,
            rounds: vec![(FIRST, confirmed(1, 6)), (FIRST, beaten(2, 1, UNDECIDED))],
            ..Ldk::default()
        };
        let node = FakeNode::over(with_undecided_loser.clone());
        let check = block_on(kv.no_onchain_send_in_the_way(
            &ActivityStore::new(kv.clone()),
            ID,
            &request(),
            &node,
            patience(),
        ));
        assert!(check.is_err());
        assert_eq!(kv.onchain_sends.open(), vec![ID]);
        assert_eq!(
            hear(&kv, &with_undecided_loser, &signed_event(Some(FIRST), 2)).unwrap(),
            vec![]
        );
        assert_eq!(kv.onchain_sends.open(), vec![ID]);

        let with_dead_loser = Ldk {
            best_height: 106,
            rounds: vec![(FIRST, confirmed(1, 6)), (FIRST, beaten(2, 1, DEAD))],
            ..Ldk::default()
        };
        assert_eq!(
            hear(&kv, &with_dead_loser, &status_event()).unwrap(),
            vec![]
        );
        assert_eq!(kv.onchain_sends.open(), Vec::<OnchainSendId>::new());
    }

    fn direct_send(version: u32, next_direct_version: u32, recorded: Recorded) -> OnchainSend {
        OnchainSend {
            request: request(),
            attempt: direct_attempt(version),
            next_direct_version,
            replaced: Vec::new(),
            recorded,
        }
    }

    fn prepared_tx(byte: u8) -> PreparedOnchainTx {
        PreparedOnchainTx {
            txid: txid(byte),
            amount_sats: 50_000,
            fee_sats: u64::from(byte) * 100,
            feerate_sat_per_kwu: 1_000 * u64::from(byte),
        }
    }

    fn direct_op(id: OnchainSendId, version: u32) -> OnchainOperationId {
        OnchainOperationId {
            payment_id: PaymentId(id.0),
            version,
        }
    }

    #[test]
    fn send_view_is_open_tracks_splice_direct_and_mixed_depths_accurately() {
        let conf = |confirmations| OnchainTxStatus::Confirmed {
            height: 100,
            block_hash: BlockHash::all_zeros(),
            confirmations,
        };
        let beat = OnchainTxStatus::Conflicted {
            by: txid(99),
            height: 100,
        };
        let splice_signed = send(versions(&[7]));
        for (expected, round) in [
            (true, confirmed(7, 5)),
            (false, confirmed(7, 6)),
            (false, beaten(7, 9, DEAD)),
        ] {
            let view = view_of(Splices {
                best_height: 105,
                rounds: vec![round],
                ..Splices::default()
            });
            assert_eq!(view.is_open(&splice_signed), expected);
        }

        let direct_signed = direct_send(0, 1, versions(&[8]));
        for (expected, best_height, status) in [
            (true, 100, None),
            (true, 100, Some(OnchainTxStatus::Unconfirmed)),
            (true, 104, Some(conf(5))),
            (false, 105, Some(conf(6))),
            (true, 104, Some(beat.clone())),
            (false, 105, Some(beat)),
        ] {
            let view = SendView {
                direct: DirectView {
                    best_height,
                    tx_statuses: status.into_iter().map(|s| (txid(8), s)).collect(),
                    ..DirectView::default()
                },
                splices: Splices::default(),
                tx_deltas: HashMap::new(),
            };
            assert_eq!(view.is_open(&direct_signed), expected);
        }

        let mixed = OnchainSend {
            replaced: vec![FIRST],
            ..direct_send(0, 1, versions(&[7, 8]))
        };
        let mixed_splice_open = SendView {
            direct: DirectView {
                best_height: 105,
                tx_statuses: HashMap::from([(txid(8), conf(6))]),
                ..DirectView::default()
            },
            splices: Splices {
                best_height: 105,
                rounds: vec![beaten(7, 99, SIGNED)],
                ..Splices::default()
            },
            tx_deltas: HashMap::new(),
        };
        assert!(mixed_splice_open.is_open(&mixed));
        let mixed_both_final = SendView {
            splices: Splices {
                best_height: 105,
                rounds: vec![beaten(7, 99, DEAD)],
                ..Splices::default()
            },
            ..mixed_splice_open
        };
        assert!(!mixed_both_final.is_open(&mixed));
    }

    #[test]
    fn direct_send_settling_handles_at_start_live_fail_stopped_and_prepared() {
        let negotiating = direct_send(0, 1, Recorded::Negotiating);
        let prepared = prepared_tx(7);

        let absent_view = SendView::default();
        assert_eq!(
            negotiating
                .clone()
                .settled(&absent_view, None, Settle::AtStart)
                .map(|s| s.recorded),
            Some(interrupted())
        );

        let stopped_view = SendView {
            direct: DirectView {
                fail_stopped: true,
                ..DirectView::default()
            },
            splices: Splices::default(),
            tx_deltas: HashMap::new(),
        };
        assert_eq!(
            negotiating.clone().settled(
                &stopped_view,
                Some(EndedAttempt::Direct(OnchainSendFailure::Refused)),
                Settle::Live {
                    accepted: &[],
                    reported: &[],
                },
            ),
            None
        );

        assert_eq!(
            negotiating
                .clone()
                .settled(
                    &absent_view,
                    Some(EndedAttempt::Direct(OnchainSendFailure::Refused)),
                    Settle::Live {
                        accepted: &[],
                        reported: &[],
                    },
                )
                .map(|s| s.recorded),
            Some(Recorded::Failed(OnchainSendFailure::Refused))
        );

        let found_view = SendView {
            direct: DirectView {
                prepared: PreparedState::Found(prepared),
                ..DirectView::default()
            },
            splices: Splices::default(),
            tx_deltas: HashMap::new(),
        };
        assert_eq!(
            negotiating.shown(&found_view),
            shown_as(SignedState::Confirming, version(7))
        );
        assert_eq!(
            negotiating.payment(ID, &found_view).built_amount,
            Some(Sat(prepared.amount_sats))
        );
        let reconciled = negotiating
            .clone()
            .settled(&found_view, None, Settle::AtStart)
            .unwrap();
        assert_eq!(reconciled.recorded, versions(&[7]));
        assert_eq!(
            reconciled.attempt.built,
            Some(Built {
                amount: Sat(prepared.amount_sats),
                fee: Sat(prepared.fee_sats),
            })
        );

        assert_eq!(negotiating.query(ID).direct_op, Some(direct_op(ID, 0)));
        assert_eq!(reconciled.query(ID).direct_op, None);
        let late_splice_signed = OnchainSend {
            replaced: vec![FIRST],
            ..direct_send(0, 1, versions(&[5]))
        };
        assert_eq!(
            late_splice_signed.query(ID).direct_op,
            Some(direct_op(ID, 0))
        );
    }

    #[test]
    fn corrupt_prepared_record_passes_over_in_background_and_errors_500_on_get_and_same_id_post() {
        let (memory, kv) = store();
        let corrupt_id = id(1);
        let healthy_id = id(2);
        put(
            &memory,
            corrupt_id,
            encode(&direct_send(0, 1, Recorded::Negotiating)),
        );
        put(&memory, healthy_id, encode(&unsigned(2)));

        let ldk = Ldk {
            prepared: HashMap::from([(direct_op(corrupt_id, 0), Ok(PreparedState::Corrupt))]),
            ..Ldk::default()
        };

        repair_by(&kv, &ldk).unwrap();
        assert_eq!(read(&kv, corrupt_id).recorded, Recorded::Negotiating);
        assert_eq!(read(&kv, healthy_id).recorded, interrupted());
        assert!(!kv.onchain_sends.open().contains(&corrupt_id));

        block_on(async {
            let held = kv.onchain_sends.lock(corrupt_id).await;
            kv.onchain_sends.set_open(&held, true);
        });
        assert_eq!(hear(&kv, &ldk, &sync_event()).unwrap(), vec![]);
        assert_eq!(read(&kv, corrupt_id).recorded, Recorded::Negotiating);
        assert!(!kv.onchain_sends.open().contains(&corrupt_id));

        block_on(async {
            let held = kv.onchain_sends.lock(corrupt_id).await;
            kv.onchain_sends.set_open(&held, true);
        });
        let req = request();
        let other = block_on(kv.settle_and_check_other_onchain_sends(
            &ActivityStore::new(kv.clone()),
            Some(id(9)),
            Some(&req),
            &ldk.oracle(),
        ))
        .unwrap();
        assert!(other.duplicate.is_none());
        assert_eq!(other.negotiating, Vec::<UserSpliceId>::new());
        assert!(!kv.onchain_sends.open().contains(&corrupt_id));

        assert!(matches!(
            block_on(kv.onchain_payment(corrupt_id, &ldk.oracle())),
            Err(SettleError::CorruptPrepared { id, version: 0 }) if id == corrupt_id
        ));

        let node = FakeNode::over(ldk);
        let in_the_way = block_on(kv.no_onchain_send_in_the_way(
            &ActivityStore::new(kv.clone()),
            corrupt_id,
            &req,
            &node,
            patience(),
        ))
        .unwrap_err();
        assert!(matches!(
            in_the_way.reason(),
            OnchainSendReason::Unread(SettleError::CorruptPrepared { id, version: 0 })
                if *id == corrupt_id
        ));
        let starting = block_on(SpliceSlot::default().start());
        let cleared = block_on(kv.clear_onchain_send(
            ActivityStore::new(kv.clone()),
            starting,
            corrupt_id,
            req,
            node,
            patience(),
        ))
        .err()
        .unwrap();
        assert!(matches!(
            cleared.reason(),
            OnchainSendReason::Unread(SettleError::CorruptPrepared { id, version: 0 })
                if *id == corrupt_id
        ));
    }

    #[test]
    fn prepared_io_error_fails_repair_loop_and_get_without_marking_send_failed() {
        let (memory, kv) = store();
        put(
            &memory,
            ID,
            encode(&direct_send(0, 1, Recorded::Negotiating)),
        );
        let ldk = Ldk {
            prepared: HashMap::from([(direct_op(ID, 0), Err(NodeError::PersistenceFailed))]),
            ..Ldk::default()
        };

        assert!(matches!(
            repair_by(&kv, &ldk),
            Err(SettleError::Prepared {
                id,
                version: 0,
                source: NodeError::PersistenceFailed,
            }) if id == ID
        ));
        assert_eq!(read(&kv, ID).recorded, Recorded::Negotiating);

        block_on(async {
            let held = kv.onchain_sends.lock(ID).await;
            kv.onchain_sends.set_open(&held, true);
        });
        assert!(matches!(
            hear(&kv, &ldk, &sync_event()),
            Err(SettleError::Prepared {
                id,
                version: 0,
                source: NodeError::PersistenceFailed,
            }) if id == ID
        ));
        assert_eq!(read(&kv, ID).recorded, Recorded::Negotiating);

        assert!(matches!(
            block_on(kv.onchain_payment(ID, &ldk.oracle())),
            Err(SettleError::Prepared {
                id,
                version: 0,
                source: NodeError::PersistenceFailed,
            }) if id == ID
        ));
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "checks startup repair and live reconciliation direct-send broadcasts together"
    )]
    fn startup_repair_and_live_reconciliation_broadcast_prepared_direct_sends() {
        let (memory, kv) = store();
        let unrecorded_id = id(1);
        let confirming_id = id(2);
        let confirmed_id = id(3);

        put(
            &memory,
            unrecorded_id,
            encode(&direct_send(0, 1, Recorded::Negotiating)),
        );
        let signed_confirming = OnchainSend {
            attempt: Attempt {
                built: Some(BUILT),
                ..direct_attempt(0)
            },
            ..direct_send(0, 1, versions(&[2]))
        };
        put(&memory, confirming_id, encode(&signed_confirming));
        let signed_confirmed = OnchainSend {
            attempt: Attempt {
                built: Some(BUILT),
                ..direct_attempt(0)
            },
            ..direct_send(0, 1, versions(&[3]))
        };
        put(&memory, confirmed_id, encode(&signed_confirmed));

        let ldk = Ldk {
            best_height: 105,
            prepared: HashMap::from([(
                direct_op(unrecorded_id, 0),
                Ok(PreparedState::Found(prepared_tx(1))),
            )]),
            tx_statuses: HashMap::from([
                (txid(2), OnchainTxStatus::Unconfirmed),
                (
                    txid(3),
                    OnchainTxStatus::Confirmed {
                        height: 100,
                        block_hash: BlockHash::all_zeros(),
                        confirmations: 6,
                    },
                ),
            ]),
            ..Ldk::default()
        };

        let broadcast_ops = RefCell::new(Vec::new());
        block_on(repair(
            &kv,
            &ActivityStore::new(kv.clone()),
            |id, query| ldk.view(id, &query, ldk.fail_stopped),
            |send_id, op_id| {
                // Record must already hold the signed version before broadcast runs.
                if send_id == unrecorded_id {
                    let stored = decode(&raw(&memory, unrecorded_id)).unwrap();
                    assert_eq!(stored.recorded, versions(&[1]));
                    assert!(stored.attempt.built.is_some());
                }
                broadcast_ops.borrow_mut().push(op_id);
                Ok(())
            },
        ))
        .unwrap();
        let mut broadcast_ops = broadcast_ops.into_inner();
        broadcast_ops.sort_by_key(|op| op.payment_id.0);
        assert_eq!(
            broadcast_ops,
            vec![direct_op(unrecorded_id, 0), direct_op(confirming_id, 0)]
        );
        assert_eq!(read(&kv, unrecorded_id).recorded, versions(&[1]));
        assert!(kv.onchain_sends.open().contains(&unrecorded_id));
        assert!(kv.onchain_sends.open().contains(&confirming_id));
        assert!(!kv.onchain_sends.open().contains(&confirmed_id));

        let (memory, kv) = store();
        put(
            &memory,
            ID,
            encode(&direct_send(0, 1, Recorded::Negotiating)),
        );
        block_on(async {
            let held = kv.onchain_sends.lock(ID).await;
            kv.onchain_sends.set_open(&held, true);
        });
        let live_ldk = Ldk {
            prepared: HashMap::from([(direct_op(ID, 0), Ok(PreparedState::Found(prepared_tx(7))))]),
            ..Ldk::default()
        };
        let oracle = live_ldk.oracle();
        let events = block_on(handle_event_with(
            &kv,
            &ActivityStore::new(kv.clone()),
            &sync_event(),
            &oracle,
        ))
        .unwrap();
        assert_eq!(
            events,
            vec![OnchainSendEvent::Confirming {
                id: ID,
                txid: txid(7),
            }]
        );
        assert_eq!(oracle.broadcasts(), vec![direct_op(ID, 0)]);
        assert_eq!(read(&kv, ID).recorded, versions(&[7]));
    }

    #[test]
    fn a_failed_record_write_does_not_broadcast_and_broadcast_error_keeps_signed() {
        let fail_memory = Arc::new(Memory::default());
        put(
            &fail_memory,
            ID,
            encode(&direct_send(0, 1, Recorded::Negotiating)),
        );
        let fail_kv = interleaved(&fail_memory, 0);
        let fail_ldk = Ldk {
            prepared: HashMap::from([(direct_op(ID, 0), Ok(PreparedState::Found(prepared_tx(7))))]),
            ..Ldk::default()
        };
        let broadcasts_after_write_err = RefCell::new(Vec::new());
        assert!(matches!(
            block_on(repair(
                &fail_kv,
                &ActivityStore::new(fail_kv.clone()),
                |id, query| fail_ldk.view(id, &query, fail_ldk.fail_stopped),
                |_, op_id| {
                    broadcasts_after_write_err.borrow_mut().push(op_id);
                    Ok(())
                },
            )),
            Err(SettleError::Kv(KvError::Io { .. }))
        ));
        assert_eq!(broadcasts_after_write_err.into_inner(), Vec::new());

        let err_memory = Arc::new(Memory::default());
        let (_, err_kv) = SharedStore::pair(PaginatedKVStoreSyncWrapper(Arc::clone(&err_memory)));
        put(
            &err_memory,
            ID,
            encode(&direct_send(0, 1, Recorded::Negotiating)),
        );
        assert!(matches!(
            block_on(repair(
                &err_kv,
                &ActivityStore::new(err_kv.clone()),
                |id, query| fail_ldk.view(id, &query, fail_ldk.fail_stopped),
                |id, op_id| Err(SettleError::Broadcast {
                    id,
                    version: op_id.version,
                    source: NodeError::PersistenceFailed,
                }),
            )),
            Err(SettleError::Broadcast {
                id,
                version: 0,
                source: NodeError::PersistenceFailed,
            }) if id == ID
        ));
        assert_eq!(read(&err_kv, ID).recorded, versions(&[7]));
    }

    #[test]
    fn late_splice_negotiated_on_unbuilt_direct_send_records_prepared_before_broadcasting() {
        let (memory, kv) = store();
        let mixed = OnchainSend {
            replaced: vec![FIRST],
            ..direct_send(0, 1, Recorded::Negotiating)
        };
        put(&memory, ID, encode(&mixed));
        let ldk = Ldk {
            channels: vec![channel(vec![candidate(FIRST, negotiated(5))])],
            prepared: HashMap::from([(direct_op(ID, 0), Ok(PreparedState::Found(prepared_tx(7))))]),
            rounds: vec![(FIRST, round(5, SIGNED))],
            ..Ldk::default()
        };
        let oracle = ldk.oracle();
        block_on(handle_event_with(
            &kv,
            &ActivityStore::new(kv.clone()),
            &signed_event(Some(FIRST), 5),
            &oracle,
        ))
        .unwrap();
        let stored = read(&kv, ID);
        assert_eq!(stored.recorded, versions(&[5, 7]));
        assert_eq!(
            stored.attempt.built,
            Some(Built {
                amount: Sat(50_000),
                fee: Sat(700),
            })
        );
        assert_eq!(oracle.broadcasts(), vec![direct_op(ID, 0)]);
    }

    #[test]
    fn classify_startup_broadcast_passes_over_corrupt_or_missing_and_fails_on_store_errors() {
        let op = direct_op(ID, 3);
        assert!(
            classify_startup_broadcast(
                ID,
                op,
                Ok(PreparedBroadcastOutcome::Broadcast { txid: txid(7) }),
            )
            .is_ok()
        );
        assert!(
            classify_startup_broadcast(
                ID,
                op,
                Ok(PreparedBroadcastOutcome::Skipped { txid: txid(7) }),
            )
            .is_ok()
        );
        assert!(
            classify_startup_broadcast(ID, op, Err(NodeError::CorruptPreparedOnchainTx)).is_ok()
        );
        assert!(classify_startup_broadcast(ID, op, Err(NodeError::InvalidPaymentId)).is_ok());
        assert!(matches!(
            classify_startup_broadcast(ID, op, Err(NodeError::PersistenceFailed)),
            Err(SettleError::Broadcast {
                id,
                version: 3,
                source: NodeError::PersistenceFailed,
            }) if id == ID
        ));
        assert!(matches!(
            classify_startup_broadcast(ID, op, Err(NodeError::FailStopped)),
            Err(SettleError::Broadcast {
                id,
                version: 3,
                source: NodeError::FailStopped,
            }) if id == ID
        ));
    }

    #[test]
    fn is_retry_covers_all_four_splice_and_direct_transition_pairs() {
        let first_splice = send(Recorded::Negotiating);
        assert!(!first_splice.is_retry());

        let first_direct = direct_send(0, 1, Recorded::Negotiating);
        assert!(!first_direct.is_retry());

        let splice_to_splice = OnchainSend {
            attempt: attempt(SECOND),
            replaced: vec![FIRST],
            ..send(Recorded::Negotiating)
        };
        assert!(splice_to_splice.is_retry());

        let splice_to_direct = OnchainSend {
            replaced: vec![FIRST],
            ..direct_send(0, 1, Recorded::Negotiating)
        };
        assert!(splice_to_direct.is_retry());

        let direct_to_direct = direct_send(1, 2, Recorded::Negotiating);
        assert!(direct_to_direct.is_retry());

        let direct_to_splice = OnchainSend {
            next_direct_version: 1,
            ..send(Recorded::Negotiating)
        };
        assert!(direct_to_splice.is_retry());
    }

    #[test]
    fn negotiating_onchain_sends_and_other_scan_exclude_direct_attempts() {
        let (memory, kv) = store();
        let direct_id = id(1);
        let splice_id = id(2);
        put(
            &memory,
            direct_id,
            encode(&direct_send(0, 1, Recorded::Negotiating)),
        );
        put(&memory, splice_id, encode(&unsigned(2)));
        block_on(async {
            for each in [direct_id, splice_id] {
                let held = kv.onchain_sends.lock(each).await;
                kv.onchain_sends.set_open(&held, true);
            }
        });

        assert_eq!(
            block_on(kv.negotiating_onchain_sends(None)).unwrap(),
            vec![UserSpliceId(2)]
        );

        let ldk = Ldk {
            fail_stopped: true,
            pending: vec![UserSpliceId(2)],
            ..Ldk::default()
        };
        assert_eq!(
            block_on(kv.settle_other_negotiating_onchain_sends(
                &ActivityStore::new(kv.clone()),
                None,
                &ldk.oracle(),
            ))
            .unwrap(),
            vec![UserSpliceId(2)]
        );
    }

    proptest! {
        #[test]
        fn every_record_decodes_to_the_send_it_was_encoded_from(send in any_send()) {
            prop_assert_eq!(decode(&encode(&send)), Ok(send));
        }

        #[test]
        fn a_record_cut_short_is_undecodable(send in any_send(), cut: prop::sample::Index) {
            let bytes = encode(&send);
            prop_assert!(decode(&bytes[..cut.index(bytes.len())]).is_err());
        }

        #[test]
        fn a_damaged_record_is_undecodable_or_reads_as_what_it_holds(
            send in any_send(),
            at: prop::sample::Index,
            byte: u8,
        ) {
            let mut bytes = encode(&send);
            let at = at.index(bytes.len());
            bytes[at] = byte;
            if let Ok(read) = decode(&bytes) {
                prop_assert_eq!(decode(&encode(&read)), Ok(read));
            }
        }

        #[test]
        fn no_change_alters_the_request_or_drops_a_signed_version_or_an_attempt(
            steps in proptest::collection::vec(any_step(), 1..12),
        ) {
            let mut known = send(Recorded::Negotiating);
            for step in steps {
                let before = known.clone();
                let changed = match step {
                    Step::Begin(request, attempt, splices) => {
                        let prior = known.clone().into_prior(ID, &request, &view_of(splices));
                        prior.ok().map(|prior| {
                            let (attempt, next_direct_version) = match attempt.kind {
                                AttemptKind::Direct { .. } => {
                                    let version = prior.next_direct_version;
                                    (
                                        Attempt {
                                            kind: AttemptKind::Direct { version },
                                            ..attempt
                                        },
                                        version + 1,
                                    )
                                }
                                AttemptKind::SpliceOut(_) => (attempt, prior.next_direct_version),
                            };
                            OnchainSend {
                                request,
                                attempt,
                                next_direct_version,
                                replaced: prior.replaced,
                                recorded: Recorded::Negotiating,
                            }
                        })
                    }
                    Step::Built(splice, built) => known.clone().with_built(splice, built),
                    Step::Settle(splices, ended) => known.clone().settled(
                        &view_of(splices),
                        ended.map(EndedAttempt::Splice),
                        Settle::AtStart,
                    ),
                    Step::Sign(splice, version, mut splices) => {
                        splices.listed.push(Round {
                            user_splice_id: Some(splice),
                            version,
                            built: None,
                        });
                        let after = known.clone().with_round(splice, version.txid, &splices);
                        let on_record = signed(after.as_ref().unwrap_or(&known))
                            .iter()
                            .any(|known| known.txid == version.txid);
                        prop_assert!(on_record || !known.holds(splice));
                        prop_assert!(after.is_none() || known.holds(splice));
                        after
                    }
                };
                known = changed.unwrap_or(known);
                prop_assert_eq!(&known.request, &before.request);
                let after = signed(&known);
                prop_assert!(after.len() >= signed(&before).len());
                let kept: Vec<_> = signed(&before)
                    .iter()
                    .filter_map(|before| {
                        after.iter().position(|after| {
                            after.txid == before.txid
                                && (before.cost.is_none() || after.cost == before.cost)
                        })
                    })
                    .collect();
                prop_assert_eq!(kept.len(), signed(&before).len());
                prop_assert!(kept.is_sorted());
                prop_assert!(known.replaced.starts_with(&before.replaced));
                if let Some(before_splice) = before.current_user_splice_id() {
                    prop_assert!(known.holds(before_splice));
                }
                prop_assert!(known.next_direct_version >= before.next_direct_version);
                let is_signed = |send: &OnchainSend| matches!(send.recorded, Recorded::Signed(_));
                prop_assert!(!is_signed(&before) || is_signed(&known));
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: ProptestConfig::default().cases * 4,
            ..ProptestConfig::default()
        })]

        #[test]
        fn a_send_pays_at_most_once_and_reads_as_failed_only_when_it_cannot_pay(
            choices in proptest::collection::vec(any::<prop::sample::Index>(), 1..60),
        ) {
            let mut world = World::new();
            let mut made = Vec::new();
            for choice in choices {
                let moved = *choice.get(&world.moves());
                made.push(moved);
                world.make(moved);
                let payments = world.payments();
                prop_assert!(payments.len() <= 1, "paid by {payments:?}: {made:?}");
                prop_assert!(
                    !world.may_pay() || !may_retry(&world.kv, &world.answer()),
                    "a retry may begin: {made:?}"
                );
                let is_shown = shown(&world.kv, &world.answer());
                if matches!(is_shown, Shown::Failed(_)) {
                    world.was_shown_failed = true;
                }
                prop_assert!(
                    !world.was_shown_failed || (!world.may_pay() && payments.is_empty()),
                    "may pay after reading failed: {is_shown:?}: {made:?}"
                );
                prop_assert!(
                    !matches!(is_shown, Shown::Failed(_)) || !world.may_pay(),
                    "{is_shown:?}: {made:?}"
                );
                prop_assert!(
                    !world.may_be_out() || matches!(is_shown, Shown::Signed(_)),
                    "{is_shown:?}: {made:?}"
                );
                let recorded = signed(&read(&world.kv, ID));
                let is_recorded = |paid| recorded.iter().any(|version| version.txid == txid(paid));
                let is_final = if payments.is_empty() {
                    !world.may_pay() && !matches!(read(&world.kv, ID).recorded, Recorded::Negotiating)
                } else {
                    world.is_paid_for_good() && payments.into_iter().all(is_recorded)
                };
                prop_assert!(is_final || world.kv.onchain_sends.open() == [ID], "closed: {made:?}");
            }
            // The node runs on with nothing new: any mid-drop finishes, spends get deep, every
            // report arrives and LDK's queue empties.
            world.make(Move::Fails);
            for at in 0..world.fundings.len() {
                world.deepen(at);
            }
            while !world.events.is_empty() {
                world.deliver();
            }
            world.make(Move::Drain);
            let is_shown = shown(&world.kv, &world.answer());
            match (world.payments().as_slice(), is_shown) {
                ([paid], Shown::Signed(send)) => {
                    let is_confirmed = matches!(send.state, SignedState::Confirmed { .. });
                    prop_assert!(
                        is_confirmed && send.version.txid == txid(*paid),
                        "{send:?}: {made:?}"
                    );
                }
                ([], _) if world.may_pay() => {}
                ([], Shown::Failed(_)) => {}
                ([], Shown::Signed(send)) => {
                    prop_assert!(
                        world.was_signed && send.state == SignedState::Conflicted,
                        "{send:?}: {made:?}"
                    );
                }
                (_, is_shown) => prop_assert!(false, "{is_shown:?} at the end: {made:?}"),
            }
        }
    }

    /// The request's fee as versions 1 to 3 hold it.
    fn encode_fee_in_sat_per_vb(out: &mut Vec<u8>, fee: FeeSelection) {
        match fee {
            FeeSelection::Custom(named) => {
                encode_optional(out, Some([named.rate.sat_per_vb_ceil().get()]));
                out.push(u8::from(named.below_estimate));
            }
            FeeSelection::Priority(priority) => {
                assert_eq!(priority, FeePriority::Medium);
                out.push(0);
            }
        }
    }

    fn v1_bytes_of(send: &OnchainSend) -> Vec<u8> {
        let AttemptKind::SpliceOut(uid) = send.attempt.kind else {
            panic!("v1 only encodes splice-out");
        };
        let mut out = vec![1_u8];
        let address = send.request.address.to_string();
        out.extend_from_slice(&(address.len() as u64).to_be_bytes());
        out.extend_from_slice(address.as_bytes());
        encode_optional(
            &mut out,
            match send.request.amount {
                Amount::All => None,
                Amount::Exact(exact) => Some([Msat::from(exact.sat()).0]),
            },
        );
        encode_fee_in_sat_per_vb(&mut out, send.request.fee);
        out.extend_from_slice(&send.attempt.estimate.sat_per_kwu().to_be_bytes());
        out.push(SPLICE_OUT);
        out.extend_from_slice(&uid.0.to_be_bytes());
        encode_optional(
            &mut out,
            send.attempt
                .built
                .map(|built| [built.amount.0, built.fee.0]),
        );
        out.extend_from_slice(&(send.replaced.len() as u64).to_be_bytes());
        for replaced in &send.replaced {
            out.extend_from_slice(&replaced.0.to_be_bytes());
        }
        let Recorded::Signed(signed) = &send.recorded else {
            panic!("expected signed");
        };
        out.push(2);
        out.extend_from_slice(&(signed.versions.iter().count() as u64).to_be_bytes());
        for SignedVersion { txid, cost } in signed.versions.iter() {
            out.extend_from_slice(&txid.to_byte_array());
            encode_optional(
                &mut out,
                cost.map(|cost| [cost.fee.0, cost.rate.sat_per_kwu()]),
            );
        }
        out
    }

    fn v2_bytes_of(send: &OnchainSend) -> Vec<u8> {
        let mut bytes = encode(send);
        bytes[0] = 2;
        // The request's fee follows the version, the address and the amount.
        let amount = if send.request.amount == Amount::All {
            1
        } else {
            9
        };
        let fee = 1 + 8 + send.request.address.to_string().len() + amount;
        assert_eq!(send.request.fee, FeeSelection::default());
        assert_eq!(bytes.remove(fee + 1), 1);
        if let Recorded::Signed(_) = &send.recorded {
            // Strip v3 tail: bump_splices count (8) + pending Option<u32> (1) + latest Option<u32> (1).
            bytes.truncate(bytes.len() - 10);
        }
        bytes
    }

    fn built_direct_send(
        base: u32,
        next: u32,
        versions: &[u8],
        pending_direct_bump: Option<u32>,
        latest_direct_bump: Option<u32>,
    ) -> OnchainSend {
        OnchainSend {
            attempt: Attempt {
                built: Some(BUILT),
                ..direct_attempt(base)
            },
            ..direct_send(
                base,
                next,
                Recorded::Signed(SignedRecord {
                    versions: Versions {
                        first: version(versions[0]),
                        later: versions[1..].iter().copied().map(version).collect(),
                    },
                    bump_splices: Vec::new(),
                    pending_direct_bump,
                    latest_direct_bump,
                }),
            )
        }
    }

    #[test]
    fn a_direct_version_not_just_below_next_makes_the_record_unreadable() {
        let negotiating = OnchainSend {
            attempt: direct_attempt(0),
            ..direct_send(0, 2, Recorded::Negotiating)
        };
        let stale_pending = built_direct_send(0, 3, &[7], Some(1), None);
        for (bad, expected) in [
            (
                negotiating,
                RecordDecodeError::InvalidDirectVersion {
                    next: 2,
                    version: 0,
                },
            ),
            (
                stale_pending,
                RecordDecodeError::InvalidPendingDirectBump {
                    base: 0,
                    latest: None,
                    next: 3,
                    pending: 1,
                },
            ),
        ] {
            assert_eq!(decode(&encode(&bad)), Err(expected));
            let (memory, kv) = store();
            put(&memory, ID, encode(&bad));
            assert!(matches!(
                block_on(kv.stored_record(ID)),
                Ok(Stored::Unreadable)
            ));
        }
    }

    #[test]
    fn record_v3_decodes_v1_and_v2_and_rejects_invalid_bump_invariants() {
        let splice_signed = send(versions(&[7]));
        assert_eq!(decode(&v1_bytes_of(&splice_signed)), Ok(splice_signed));

        let direct_signed = built_direct_send(0, 1, &[7], None, None);
        assert_eq!(decode(&v2_bytes_of(&direct_signed)), Ok(direct_signed));

        let v3_direct = built_direct_send(0, 3, &[7, 9], Some(2), Some(1));
        assert_eq!(decode(&encode(&v3_direct)), Ok(v3_direct));

        let v3_splice = OnchainSend {
            recorded: Recorded::Signed(SignedRecord {
                versions: Versions::one(version(7)),
                bump_splices: vec![UserSpliceId(99)],
                pending_direct_bump: None,
                latest_direct_bump: None,
            }),
            ..send(Recorded::Negotiating)
        };
        assert_eq!(decode(&encode(&v3_splice)), Ok(v3_splice));

        let bad_bump_splices = OnchainSend {
            recorded: Recorded::Signed(SignedRecord {
                versions: Versions::one(version(7)),
                bump_splices: vec![UserSpliceId(99)],
                pending_direct_bump: None,
                latest_direct_bump: None,
            }),
            ..built_direct_send(0, 1, &[7], None, None)
        };
        assert_eq!(
            decode(&encode(&bad_bump_splices)),
            Err(RecordDecodeError::BumpSplicesWithoutSpliceAttempt)
        );

        let pending_on_splice = OnchainSend {
            recorded: Recorded::Signed(SignedRecord {
                versions: Versions::one(version(7)),
                bump_splices: Vec::new(),
                pending_direct_bump: Some(1),
                latest_direct_bump: None,
            }),
            ..send(Recorded::Negotiating)
        };
        assert_eq!(
            decode(&encode(&pending_on_splice)),
            Err(RecordDecodeError::DirectBumpWithoutBuiltDirect)
        );

        let latest_on_unbuilt = OnchainSend {
            attempt: direct_attempt(0),
            ..built_direct_send(0, 1, &[7, 9], None, Some(1))
        };
        assert_eq!(
            decode(&encode(&latest_on_unbuilt)),
            Err(RecordDecodeError::DirectBumpWithoutBuiltDirect)
        );

        for (next, vers, latest) in [(2, vec![7], 1), (2, vec![7, 9], 0), (2, vec![7, 9], 2)] {
            let bad = built_direct_send(0, next, &vers, None, Some(latest));
            assert_eq!(
                decode(&encode(&bad)),
                Err(RecordDecodeError::InvalidLatestDirectBump {
                    base: 0,
                    latest,
                    next,
                    version_count: vers.len(),
                })
            );
        }

        for (next, latest, pending) in [(2, None, 0), (2, None, 2), (3, Some(1), 1)] {
            let bad = built_direct_send(0, next, &[7, 9], Some(pending), latest);
            assert_eq!(
                decode(&encode(&bad)),
                Err(RecordDecodeError::InvalidPendingDirectBump {
                    base: 0,
                    latest,
                    next,
                    pending,
                })
            );
        }
    }

    proptest! {
        #[test]
        fn v3_encode_decode_round_trips_reachable_direct_and_splice_bump_states(
            request in any_request(),
            base in 0..=10_u32,
            has_latest in any::<bool>(),
            has_pending in any::<bool>(),
            first in any_version(),
            extra_versions in proptest::collection::vec(any_version(), 0..3),
            bump_splices in proptest::collection::vec(any::<u128>().prop_map(UserSpliceId), 0..4),
        ) {
            let mut later = extra_versions;
            if has_latest && later.is_empty() {
                later.push(version(9));
            }
            let latest_direct_bump = has_latest.then_some(base + 1);
            let pending_direct_bump = has_pending.then_some(base + if has_latest { 2 } else { 1 });
            let next_direct_version = base + 1 + u32::from(has_latest) + u32::from(has_pending);
            let direct = OnchainSend {
                request: request.clone(),
                attempt: Attempt {
                    estimate: ESTIMATE,
                    kind: AttemptKind::Direct { version: base },
                    built: Some(BUILT),
                },
                next_direct_version,
                replaced: if bump_splices.is_empty() { Vec::new() } else { vec![FIRST] },
                recorded: Recorded::Signed(SignedRecord {
                    versions: Versions { first, later: later.clone() },
                    bump_splices: bump_splices.clone(),
                    pending_direct_bump,
                    latest_direct_bump,
                }),
            };
            prop_assert_eq!(decode(&encode(&direct)), Ok(direct));

            let splice = OnchainSend {
                request,
                attempt: attempt(FIRST),
                next_direct_version: 0,
                replaced: Vec::new(),
                recorded: Recorded::Signed(SignedRecord {
                    versions: Versions { first, later },
                    bump_splices,
                    pending_direct_bump: None,
                    latest_direct_bump: None,
                }),
            };
            prop_assert_eq!(decode(&encode(&splice)), Ok(splice));
        }
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "covers replay, non-bump, signed-round, and terminal bump_failed filters"
    )]
    fn bump_failed_event_filters_replay_non_bump_ids_signed_rounds_and_non_confirming() {
        let bump_id = UserSpliceId(99);
        let signed_bump = OnchainSend {
            replaced: vec![UserSpliceId(50)],
            recorded: Recorded::Signed(SignedRecord {
                versions: Versions::one(version(7)),
                bump_splices: vec![bump_id],
                pending_direct_bump: None,
                latest_direct_bump: None,
            }),
            ..send(Recorded::Negotiating)
        };
        let (memory, kv) = store();
        put(&memory, ID, encode(&signed_bump));
        let base_ldk = Ldk {
            rounds: vec![(FIRST, round(7, SIGNED))],
            ..Ldk::default()
        };

        let events = block_on(handle_event_with(
            &kv,
            &ActivityStore::new(kv.clone()),
            &failed_event(bump_id),
            &base_ldk.oracle(),
        ))
        .unwrap();
        assert!(events.contains(&OnchainSendEvent::BumpFailed {
            id: ID,
            bump_id: public_bump_id(bump_id),
            reason: OnchainSendFailure::PeerDisconnected,
        }));

        let dead_bump_ldk = Ldk {
            rounds: vec![(FIRST, round(7, SIGNED)), (bump_id, round(9, DEAD))],
            ..Ldk::default()
        };
        let events = block_on(handle_event_with(
            &kv,
            &ActivityStore::new(kv.clone()),
            &failed_event(bump_id),
            &dead_bump_ldk.oracle(),
        ))
        .unwrap();
        assert!(events.contains(&OnchainSendEvent::BumpFailed {
            id: ID,
            bump_id: public_bump_id(bump_id),
            reason: OnchainSendFailure::PeerDisconnected,
        }));

        let mut replay_events = Vec::new();
        block_on(record_event(
            &kv,
            &ActivityStore::new(kv.clone()),
            &failed_event(bump_id),
            Queued::BeforeTheStart,
            Some(&mut replay_events),
            &base_ldk.oracle(),
        ))
        .unwrap();
        assert_eq!(replay_events, vec![]);

        for non_bump in [FIRST, UserSpliceId(50)] {
            let events = block_on(handle_event_with(
                &kv,
                &ActivityStore::new(kv.clone()),
                &failed_event(non_bump),
                &base_ldk.oracle(),
            ))
            .unwrap();
            assert!(
                !events
                    .iter()
                    .any(|e| matches!(e, OnchainSendEvent::BumpFailed { .. }))
            );
        }

        let signed_bump_ldk = Ldk {
            rounds: vec![(FIRST, round(7, SIGNED)), (bump_id, round(9, SIGNED))],
            ..Ldk::default()
        };
        let events = block_on(handle_event_with(
            &kv,
            &ActivityStore::new(kv.clone()),
            &failed_event(bump_id),
            &signed_bump_ldk.oracle(),
        ))
        .unwrap();
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, OnchainSendEvent::BumpFailed { .. }))
        );

        for terminal in [confirmed(7, 1), beaten(7, 99, DEAD)] {
            let terminal_ldk = Ldk {
                rounds: vec![(FIRST, terminal)],
                ..Ldk::default()
            };
            let events = block_on(handle_event_with(
                &kv,
                &ActivityStore::new(kv.clone()),
                &failed_event(bump_id),
                &terminal_ldk.oracle(),
            ))
            .unwrap();
            assert!(
                !events
                    .iter()
                    .any(|e| matches!(e, OnchainSendEvent::BumpFailed { .. }))
            );
        }
    }

    #[test]
    fn seen_signed_emits_confirming_on_new_replacement_txid_and_suppresses_same_pair() {
        let bump_id = UserSpliceId(99);
        let initial = OnchainSend {
            recorded: Recorded::Signed(SignedRecord {
                versions: Versions::one(version(7)),
                bump_splices: vec![bump_id],
                pending_direct_bump: None,
                latest_direct_bump: None,
            }),
            ..send(Recorded::Negotiating)
        };
        let (memory, kv) = store();
        put(&memory, ID, encode(&initial));
        let ldk_v0 = Ldk {
            rounds: vec![(FIRST, round(7, SIGNED))],
            ..Ldk::default()
        };
        repair_by(&kv, &ldk_v0).unwrap();

        assert_eq!(
            block_on(handle_event_with(
                &kv,
                &ActivityStore::new(kv.clone()),
                &status_event(),
                &ldk_v0.oracle(),
            ))
            .unwrap(),
            vec![]
        );

        let ldk_v1 = Ldk {
            rounds: vec![(FIRST, round(7, SIGNED)), (bump_id, round(9, SIGNED))],
            ..Ldk::default()
        };
        assert_eq!(
            block_on(handle_event_with(
                &kv,
                &ActivityStore::new(kv.clone()),
                &signed_event(Some(bump_id), 9),
                &ldk_v1.oracle(),
            ))
            .unwrap(),
            vec![OnchainSendEvent::Confirming {
                id: ID,
                txid: txid(9),
            }]
        );
        assert_eq!(
            block_on(handle_event_with(
                &kv,
                &ActivityStore::new(kv.clone()),
                &status_event(),
                &ldk_v1.oracle(),
            ))
            .unwrap(),
            vec![]
        );

        let ldk_v0_confirmed = Ldk {
            rounds: vec![(FIRST, confirmed(7, 1)), (bump_id, round(9, SIGNED))],
            ..Ldk::default()
        };
        assert_eq!(
            block_on(handle_event_with(
                &kv,
                &ActivityStore::new(kv.clone()),
                &status_event(),
                &ldk_v0_confirmed.oracle(),
            ))
            .unwrap(),
            vec![OnchainSendEvent::Confirmed {
                id: ID,
                txid: txid(7),
            }]
        );
    }

    #[test]
    fn pending_direct_bump_settlement_and_startup_repair_reconcile_crash_points() {
        let pending = built_direct_send(0, 2, &[7], Some(1), None);
        let (memory, kv) = store();
        put(&memory, ID, encode(&pending));

        let absent_ok = Ldk::default();
        repair_by(&kv, &absent_ok).unwrap();
        assert_eq!(read(&kv, ID), built_direct_send(0, 2, &[7], None, None));

        put(&memory, ID, encode(&pending));
        let live_stopped = Ldk {
            fail_stopped: true,
            ..Ldk::default()
        };
        block_on(async {
            let held = kv.onchain_sends.lock(ID).await;
            kv.settle_held_send(
                &ActivityStore::new(kv.clone()),
                &held,
                pending.clone(),
                None,
                Queued::SinceTheStart,
                Observe::OutsideLoop,
                &live_stopped.oracle(),
            )
            .await
            .unwrap();
        });
        assert_eq!(read(&kv, ID).pending_direct_bump(), Some(1));

        repair_by(&kv, &live_stopped).unwrap();
        assert_eq!(read(&kv, ID).pending_direct_bump(), None);

        put(&memory, ID, encode(&pending));
        let found = Ldk {
            prepared: HashMap::from([(direct_op(ID, 1), Ok(PreparedState::Found(prepared_tx(9))))]),
            ..Ldk::default()
        };
        let broadcasts = RefCell::new(Vec::new());
        block_on(repair(
            &kv,
            &ActivityStore::new(kv.clone()),
            |id, query| found.view(id, &query, false),
            |_, op_id| {
                broadcasts.borrow_mut().push(op_id);
                Ok(())
            },
        ))
        .unwrap();
        let after = read(&kv, ID);
        assert_eq!(after.pending_direct_bump(), None);
        assert_eq!(after.latest_direct_bump(), Some(1));
        assert_eq!(broadcasts.into_inner(), vec![direct_op(ID, 1)]);

        // A subsequent restart rebroadcasts the latest direct bump version (1), not 0.
        let rebroadcasts = RefCell::new(Vec::new());
        block_on(repair(
            &kv,
            &ActivityStore::new(kv.clone()),
            |id, query| absent_ok.view(id, &query, false),
            |_, op_id| {
                rebroadcasts.borrow_mut().push(op_id);
                Ok(())
            },
        ))
        .unwrap();
        assert_eq!(rebroadcasts.into_inner(), vec![direct_op(ID, 1)]);

        // Corrupt prepared record reports the pending bump version and keeps pending_direct_bump.
        put(&memory, ID, encode(&pending));
        let corrupt = Ldk {
            prepared: HashMap::from([(direct_op(ID, 1), Ok(PreparedState::Corrupt))]),
            ..Ldk::default()
        };
        assert!(matches!(
            block_on(kv.onchain_payment(ID, &corrupt.oracle())),
            Err(SettleError::CorruptPrepared { id, version: 1 }) if id == ID
        ));
        assert_eq!(read(&kv, ID).pending_direct_bump(), Some(1));
    }

    #[test]
    fn with_negotiated_round_does_not_treat_bump_splice_as_replaced() {
        let bump_id = UserSpliceId(99);
        let send = OnchainSend {
            recorded: Recorded::Signed(SignedRecord {
                versions: Versions::one(version(7)),
                bump_splices: vec![bump_id],
                pending_direct_bump: None,
                latest_direct_bump: None,
            }),
            ..send(Recorded::Negotiating)
        };
        assert!(!send.is_retry());
        assert!(send.holds(bump_id));
        let view = view_of(Splices {
            rounds: vec![round(9, SIGNED)],
            ..Splices::default()
        });
        let updated = send
            .with_negotiated_round(ID, bump_id, txid(9), &view)
            .unwrap();
        assert!(!updated.is_retry());
        let Recorded::Signed(signed) = updated.recorded else {
            panic!("expected signed");
        };
        assert_eq!(signed.versions.len(), 2);
    }

    #[test]
    fn onchain_payment_effective_amount_and_fee_rate_preserve_named_rate_and_reflect_bumps() {
        let address = "bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080"
            .parse::<Address<NetworkUnchecked>>()
            .unwrap()
            .assume_checked();
        let named = SatPerKvb::new(1_001).unwrap();
        let exact_amount = Amount::Exact(Msat(50_000_000).try_into().unwrap());
        let make = |amount, built_amount, state| OnchainPayment {
            id: ID,
            address: address.clone(),
            amount,
            built_amount,
            estimate: FeeRate::from_sat_per_kwu(250),
            rate: ResolvedRate::Named(named),
            state,
            bump_id: None,
        };

        let negotiating_all = make(Amount::All, None, OnchainSendState::Negotiating);
        assert_eq!(negotiating_all.effective_amount(), None);
        assert_eq!(negotiating_all.effective_fee_rate(), named);

        let built_all = make(
            Amount::All,
            Some(Sat(42_000)),
            OnchainSendState::Negotiating,
        );
        assert_eq!(built_all.effective_amount(), Some(Sat(42_000)));

        let exact = make(exact_amount, None, OnchainSendState::Negotiating);
        assert_eq!(exact.effective_amount(), Some(Sat(50_000)));

        let tx = Txid::from_byte_array([1; 32]);
        let matching_cost = make(
            exact_amount,
            None,
            OnchainSendState::Signed(SignedSend {
                state: SignedState::Confirming,
                version: Version {
                    txid: tx,
                    cost: Some(Cost {
                        fee: Sat(200),
                        rate: FeeRate::from(named),
                    }),
                },
            }),
        );
        assert_eq!(matching_cost.effective_fee_rate(), named);

        let bumped = make(
            exact_amount,
            None,
            OnchainSendState::Signed(SignedSend {
                state: SignedState::Confirming,
                version: Version {
                    txid: tx,
                    cost: Some(Cost {
                        fee: Sat(600),
                        rate: FeeRate::from_sat_per_kwu(1_000),
                    }),
                },
            }),
        );
        assert_eq!(bumped.effective_fee_rate(), SatPerKvb::new(4_000).unwrap());

        let uncosted = make(
            exact_amount,
            None,
            OnchainSendState::Signed(SignedSend {
                state: SignedState::Confirming,
                version: Version {
                    txid: tx,
                    cost: None,
                },
            }),
        );
        assert_eq!(uncosted.effective_fee_rate(), named);
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "sets up two direct sends, injects a transient oracle failure on the second, and retries"
    )]
    fn phase2_settle_open_sends_preserves_first_send_events_and_broadcast_when_second_fails() {
        let (_, kv) = store();
        let activity = ActivityStore::new(kv.clone());
        let id_a = OnchainSendId([0x11; 32]);
        let id_b = OnchainSendId([0x22; 32]);
        let send_a = OnchainSend {
            attempt: direct_attempt(0),
            next_direct_version: 1,
            ..send(Recorded::Negotiating)
        };
        let send_b = OnchainSend {
            attempt: direct_attempt(0),
            next_direct_version: 1,
            ..send(Recorded::Negotiating)
        };
        let op_a = direct_op(id_a, 0);
        let op_b = direct_op(id_b, 0);
        let prep_a = PreparedState::Found(PreparedOnchainTx {
            txid: txid(0xa1),
            amount_sats: 50_000,
            fee_sats: 700,
            feerate_sat_per_kwu: 500,
        });
        let prep_b = PreparedState::Found(PreparedOnchainTx {
            txid: txid(0xb1),
            amount_sats: 50_000,
            fee_sats: 800,
            feerate_sat_per_kwu: 500,
        });

        block_on(async {
            let held_a = kv.onchain_sends.lock(id_a).await;
            kv.write_onchain_send(&held_a, &send_a).await.unwrap();
            kv.onchain_sends.set_open(&held_a, true);
            drop(held_a);
            let held_b = kv.onchain_sends.lock(id_b).await;
            kv.write_onchain_send(&held_b, &send_b).await.unwrap();
            kv.onchain_sends.set_open(&held_b, true);
            drop(held_b);

            // `onchain_sends.open()` iterates a HashSet; fault whichever send is visited second.
            let open = kv.onchain_sends.open();
            assert_eq!(open.len(), 2);
            let (first_id, second_id) = (open[0], open[1]);
            let (first_op, first_prep, first_txid, second_op, second_prep, second_txid) =
                if first_id == id_a {
                    (op_a, prep_a, txid(0xa1), op_b, prep_b, txid(0xb1))
                } else {
                    (op_b, prep_b, txid(0xb1), op_a, prep_a, txid(0xa1))
                };

            let ldk_fail_second = Ldk {
                best_height: 100,
                prepared: HashMap::from([
                    (first_op, Ok(first_prep)),
                    (second_op, Err(NodeError::PersistenceFailed)),
                ]),
                tx_statuses: HashMap::from([(
                    first_txid,
                    OnchainTxStatus::Confirmed {
                        block_hash: BlockHash::from_byte_array([0x99; 32]),
                        confirmations: 2,
                        height: 99,
                    },
                )]),
                ..Ldk::default()
            };
            let mut out_events = Vec::new();
            let mut out_broadcasts = Vec::new();
            let err = kv
                .settle_open_sends_with(
                    &activity,
                    None,
                    Queued::SinceTheStart,
                    Some(&mut out_events),
                    Some(&mut out_broadcasts),
                    &ldk_fail_second.oracle(),
                )
                .await
                .unwrap_err();
            assert!(matches!(err, SettleError::Prepared { id, .. } if id == second_id));
            assert_eq!(
                out_events,
                vec![OnchainSendEvent::Confirmed {
                    id: first_id,
                    txid: first_txid,
                }]
            );
            assert_eq!(out_broadcasts, vec![(first_id, first_op)]);

            // Retry with the second send succeeding: the first is not re-emitted and the second settles cleanly.
            let ldk_ok = Ldk {
                best_height: 100,
                prepared: HashMap::from([(first_op, Ok(first_prep)), (second_op, Ok(second_prep))]),
                tx_statuses: HashMap::from([
                    (
                        first_txid,
                        OnchainTxStatus::Confirmed {
                            block_hash: BlockHash::from_byte_array([0x99; 32]),
                            confirmations: 2,
                            height: 99,
                        },
                    ),
                    (
                        second_txid,
                        OnchainTxStatus::Confirmed {
                            block_hash: BlockHash::from_byte_array([0x99; 32]),
                            confirmations: 2,
                            height: 99,
                        },
                    ),
                ]),
                ..Ldk::default()
            };
            let mut retry_events = Vec::new();
            let mut retry_broadcasts = Vec::new();
            kv.settle_open_sends_with(
                &activity,
                None,
                Queued::SinceTheStart,
                Some(&mut retry_events),
                Some(&mut retry_broadcasts),
                &ldk_ok.oracle(),
            )
            .await
            .unwrap();
            assert_eq!(
                retry_events,
                vec![OnchainSendEvent::Confirmed {
                    id: second_id,
                    txid: second_txid,
                }]
            );
            assert_eq!(retry_broadcasts, vec![(second_id, second_op)]);
        });
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "covers write_onchain_send and record_send_activity failures with report fencing"
    )]
    fn splice_negotiation_failed_fences_report_and_retains_events_across_activity_failure() {
        struct FailSecondaryWrites {
            memory: Arc<Memory>,
            fail_secondary: &'static str,
            armed: Arc<std::sync::atomic::AtomicBool>,
        }

        impl tender_ldk_engine::lightning::util::persist::KVStoreSync for FailSecondaryWrites {
            fn read(&self, p: &str, s: &str, k: &str) -> io::Result<Vec<u8>> {
                self.memory.read(p, s, k)
            }
            fn write(&self, p: &str, s: &str, k: &str, buf: Vec<u8>) -> io::Result<()> {
                if s == self.fail_secondary && self.armed.load(Ordering::SeqCst) {
                    return Err(io::Error::new(io::ErrorKind::Other, "injected write error"));
                }
                self.memory.write(p, s, k, buf)
            }
            fn remove(&self, p: &str, s: &str, k: &str, lazy: bool) -> io::Result<()> {
                self.memory.remove(p, s, k, lazy)
            }
            fn list(&self, p: &str, s: &str) -> io::Result<Vec<String>> {
                self.memory.list(p, s)
            }
        }

        impl tender_ldk_engine::lightning::util::persist::PaginatedKVStoreSync for FailSecondaryWrites {
            fn list_paginated(
                &self,
                p: &str,
                s: &str,
                token: Option<tender_ldk_engine::lightning::util::persist::PageToken>,
            ) -> io::Result<PaginatedListResponse> {
                self.memory.list_paginated(p, s, token)
            }
        }

        impl tender_ldk_engine::io::BatchKVStoreSync for FailSecondaryWrites {
            fn write_batch(&self, ops: Vec<tender_ldk_engine::io::BatchOp>) -> io::Result<()> {
                if self.armed.load(Ordering::SeqCst)
                    && ops.iter().any(|op| {
                        matches!(
                            op,
                            tender_ldk_engine::io::BatchOp::Put {
                                secondary_namespace,
                                ..
                            } if secondary_namespace == self.fail_secondary
                        )
                    })
                {
                    return Err(io::Error::new(io::ErrorKind::Other, "injected write error"));
                }
                self.memory.write_batch(ops)
            }
        }

        // Case A: write_onchain_send fails while LDK still lists the pending splice.
        // Because kv.onchain_sends.report() is fenced until commit release, an intervening
        // Observe::OutsideLoop / settle_open_sends call must leave the send Negotiating.
        let memory_a = Arc::new(Memory::default());
        let armed_a = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let kv_a =
            KvStore::from_store(PaginatedKVStoreSyncWrapper(Arc::new(FailSecondaryWrites {
                memory: Arc::clone(&memory_a),
                fail_secondary: ONCHAIN_PAYMENTS_SECONDARY,
                armed: Arc::clone(&armed_a),
            })));
        let activity_a = ActivityStore::new(kv_a.clone());
        let ldk_pending = Ldk::with_pending(&[FIRST]);
        block_on(async {
            let held = kv_a.onchain_sends.lock(ID).await;
            kv_a.write_onchain_send(&held, &send(Recorded::Negotiating))
                .await
                .unwrap();
            kv_a.onchain_sends.set_open(&held, true);
            kv_a.onchain_sends.accept(FIRST);

            let ended = Ended {
                user_splice_id: FIRST,
                why: OnchainSendFailure::PeerDisconnected,
            };
            armed_a.store(true, Ordering::SeqCst);
            let mut out_events = Vec::new();
            let mut out_broadcasts = Vec::new();
            let err = kv_a
                .settle_held_send_with(
                    &activity_a,
                    &held,
                    send(Recorded::Negotiating),
                    Some(EndedAttempt::Splice(ended)),
                    Queued::SinceTheStart,
                    Observe::Collect(&mut out_events),
                    BroadcastMode::Defer(&mut out_broadcasts),
                    &ldk_pending.oracle(),
                )
                .await
                .unwrap_err();
            assert!(matches!(err, SettleError::Kv(_)));
            assert_eq!(kv_a.onchain_sends.reported(&held), []);
            drop(held);

            armed_a.store(false, Ordering::SeqCst);
            let mut outside_events = Vec::new();
            kv_a.settle_open_sends_with(
                &activity_a,
                None,
                Queued::SinceTheStart,
                Some(&mut outside_events),
                None,
                &ldk_pending.oracle(),
            )
            .await
            .unwrap();
            assert_eq!(outside_events, []);
            assert_eq!(
                kv_a.onchain_send(ID).await.unwrap().unwrap().recorded,
                Recorded::Negotiating
            );
        });

        // Case B: activity failure rolls back the entire atomic batch (neither onchain_payments nor
        // activity advances), keeps out_events empty and report() fenced, and retry emits Failed once.
        let memory_b = Arc::new(Memory::default());
        let armed_b = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let kv_b =
            KvStore::from_store(PaginatedKVStoreSyncWrapper(Arc::new(FailSecondaryWrites {
                memory: Arc::clone(&memory_b),
                fail_secondary: crate::kv::ACTIVITY_SECONDARY,
                armed: Arc::clone(&armed_b),
            })));
        let activity_b = ActivityStore::new(kv_b.clone());
        let ldk_gone = Ldk::default();
        block_on(async {
            let held = kv_b.onchain_sends.lock(ID).await;
            kv_b.write_onchain_send(&held, &send(Recorded::Negotiating))
                .await
                .unwrap();
            kv_b.onchain_sends.set_open(&held, true);
            kv_b.onchain_sends.accept(FIRST);

            let ended = Ended {
                user_splice_id: FIRST,
                why: OnchainSendFailure::PeerDisconnected,
            };
            armed_b.store(true, Ordering::SeqCst);
            let mut out_events = Vec::new();
            let mut out_broadcasts = Vec::new();
            let err = kv_b
                .settle_held_send_with(
                    &activity_b,
                    &held,
                    send(Recorded::Negotiating),
                    Some(EndedAttempt::Splice(ended)),
                    Queued::SinceTheStart,
                    Observe::Collect(&mut out_events),
                    BroadcastMode::Defer(&mut out_broadcasts),
                    &ldk_gone.oracle(),
                )
                .await
                .unwrap_err();
            assert!(matches!(err, SettleError::Kv(KvError::Io { .. })));
            assert_eq!(out_events, []);
            assert_eq!(kv_b.onchain_sends.reported(&held), []);
            assert_eq!(
                kv_b.onchain_send(ID).await.unwrap().unwrap().recorded,
                Recorded::Negotiating
            );

            // Clearing the fault and retrying commits Failed and emits OnchainSendEvent::Failed once.
            armed_b.store(false, Ordering::SeqCst);
            let mut retry_events = Vec::new();
            let mut retry_broadcasts = Vec::new();
            let _ = kv_b
                .settle_held_send_with(
                    &activity_b,
                    &held,
                    send(Recorded::Negotiating),
                    Some(EndedAttempt::Splice(ended)),
                    Queued::SinceTheStart,
                    Observe::Collect(&mut retry_events),
                    BroadcastMode::Defer(&mut retry_broadcasts),
                    &ldk_gone.oracle(),
                )
                .await
                .unwrap();
            assert_eq!(
                retry_events,
                vec![OnchainSendEvent::Failed {
                    id: ID,
                    reason: OnchainSendFailure::PeerDisconnected,
                }]
            );
            drop(held);

            let mut after = Vec::new();
            kv_b.settle_open_sends_with(
                &activity_b,
                None,
                Queued::SinceTheStart,
                Some(&mut after),
                None,
                &ldk_gone.oracle(),
            )
            .await
            .unwrap();
            assert_eq!(after, []);
        });
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "verifies atomic rollback on activity failure and deferred broadcast capture on retry in both phases"
    )]
    fn suppressed_direct_broadcast_captured_before_activity_failure_in_both_phases() {
        struct FailActivityWrites {
            memory: Arc<Memory>,
            fail: Arc<std::sync::atomic::AtomicBool>,
        }

        impl tender_ldk_engine::lightning::util::persist::KVStoreSync for FailActivityWrites {
            fn read(&self, p: &str, s: &str, k: &str) -> io::Result<Vec<u8>> {
                self.memory.read(p, s, k)
            }
            fn write(&self, p: &str, s: &str, k: &str, buf: Vec<u8>) -> io::Result<()> {
                if s == crate::kv::ACTIVITY_SECONDARY && self.fail.load(Ordering::SeqCst) {
                    return Err(io::Error::new(io::ErrorKind::Other, "activity fail"));
                }
                self.memory.write(p, s, k, buf)
            }
            fn remove(&self, p: &str, s: &str, k: &str, lazy: bool) -> io::Result<()> {
                self.memory.remove(p, s, k, lazy)
            }
            fn list(&self, p: &str, s: &str) -> io::Result<Vec<String>> {
                self.memory.list(p, s)
            }
        }

        impl tender_ldk_engine::lightning::util::persist::PaginatedKVStoreSync for FailActivityWrites {
            fn list_paginated(
                &self,
                p: &str,
                s: &str,
                token: Option<tender_ldk_engine::lightning::util::persist::PageToken>,
            ) -> io::Result<PaginatedListResponse> {
                self.memory.list_paginated(p, s, token)
            }
        }

        impl tender_ldk_engine::io::BatchKVStoreSync for FailActivityWrites {
            fn write_batch(&self, ops: Vec<tender_ldk_engine::io::BatchOp>) -> io::Result<()> {
                if self.fail.load(Ordering::SeqCst)
                    && ops.iter().any(|op| {
                        matches!(
                            op,
                            tender_ldk_engine::io::BatchOp::Put {
                                secondary_namespace,
                                ..
                            } if secondary_namespace == crate::kv::ACTIVITY_SECONDARY
                        )
                    })
                {
                    return Err(io::Error::new(io::ErrorKind::Other, "activity fail"));
                }
                self.memory.write_batch(ops)
            }
        }

        let memory = Arc::new(Memory::default());
        let fail = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let kv = KvStore::from_store(PaginatedKVStoreSyncWrapper(Arc::new(FailActivityWrites {
            memory: Arc::clone(&memory),
            fail: Arc::clone(&fail),
        })));
        let activity = ActivityStore::new(kv.clone());

        let id_phase1 = OnchainSendId([0x31; 32]);
        let id_phase2 = OnchainSendId([0x32; 32]);
        let op1 = direct_op(id_phase1, 0);
        let op2 = direct_op(id_phase2, 1);
        let prep1 = PreparedState::Found(PreparedOnchainTx {
            txid: txid(0xd1),
            amount_sats: 50_000,
            fee_sats: 700,
            feerate_sat_per_kwu: 500,
        });
        let prep2 = PreparedState::Found(PreparedOnchainTx {
            txid: txid(0xd2),
            amount_sats: 50_000,
            fee_sats: 900,
            feerate_sat_per_kwu: 800,
        });
        let direct_negotiating = OnchainSend {
            attempt: direct_attempt(0),
            next_direct_version: 1,
            ..send(Recorded::Negotiating)
        };
        let direct_bump_pending = built_direct_send(0, 2, &[7], Some(1), None);
        let ldk = Ldk {
            best_height: 100,
            prepared: HashMap::from([(op1, Ok(prep1)), (op2, Ok(prep2))]),
            ..Ldk::default()
        };

        block_on(async {
            // Phase 1 path: atomic batch rolls back when ACTIVITY_SECONDARY fails —
            // pending_direct_op_id stays on disk and (id_phase1, op1) is NOT captured/broadcast.
            let held1 = kv.onchain_sends.lock(id_phase1).await;
            kv.write_onchain_send(&held1, &direct_negotiating)
                .await
                .unwrap();
            let mut p1_events = Vec::new();
            let mut p1_broadcasts = Vec::new();
            let err1 = kv
                .settle_held_send_with(
                    &activity,
                    &held1,
                    direct_negotiating.clone(),
                    None,
                    Queued::SinceTheStart,
                    Observe::Collect(&mut p1_events),
                    BroadcastMode::Defer(&mut p1_broadcasts),
                    &ldk.oracle(),
                )
                .await
                .unwrap_err();
            assert!(matches!(err1, SettleError::Kv(KvError::Io { .. })));
            assert_eq!(p1_broadcasts, []);
            assert_eq!(
                kv.onchain_send(id_phase1)
                    .await
                    .unwrap()
                    .unwrap()
                    .pending_direct_op_id(id_phase1),
                Some(op1)
            );
            drop(held1);

            // Phase 2 path: atomic batch rolls back when ACTIVITY_SECONDARY fails —
            // pending_direct_bump stays on disk and (id_phase2, op2) is NOT captured/broadcast.
            let held2 = kv.onchain_sends.lock(id_phase2).await;
            kv.write_onchain_send(&held2, &direct_bump_pending)
                .await
                .unwrap();
            kv.onchain_sends.set_open(&held2, true);
            drop(held2);
            let mut p2_events = Vec::new();
            let mut p2_broadcasts = Vec::new();
            let err2 = kv
                .settle_open_sends_with(
                    &activity,
                    None,
                    Queued::SinceTheStart,
                    Some(&mut p2_events),
                    Some(&mut p2_broadcasts),
                    &ldk.oracle(),
                )
                .await
                .unwrap_err();
            assert!(matches!(err2, SettleError::Kv(KvError::Io { .. })));
            assert_eq!(p2_broadcasts, []);
            assert_eq!(
                kv.onchain_send(id_phase2)
                    .await
                    .unwrap()
                    .unwrap()
                    .pending_direct_bump(),
                Some(1)
            );

            // Once the transient fault clears, retrying captures both deferred broadcasts.
            fail.store(false, Ordering::SeqCst);
            let held1 = kv.onchain_sends.lock(id_phase1).await;
            let mut retry_p1_events = Vec::new();
            let mut retry_p1_broadcasts = Vec::new();
            let _ = kv
                .settle_held_send_with(
                    &activity,
                    &held1,
                    direct_negotiating,
                    None,
                    Queued::SinceTheStart,
                    Observe::Collect(&mut retry_p1_events),
                    BroadcastMode::Defer(&mut retry_p1_broadcasts),
                    &ldk.oracle(),
                )
                .await
                .unwrap();
            assert_eq!(retry_p1_broadcasts, vec![(id_phase1, op1)]);
            assert_eq!(
                kv.onchain_send(id_phase1)
                    .await
                    .unwrap()
                    .unwrap()
                    .pending_direct_op_id(id_phase1),
                None
            );
            drop(held1);

            let mut retry_p2_events = Vec::new();
            let mut retry_p2_broadcasts = Vec::new();
            kv.settle_open_sends_with(
                &activity,
                None,
                Queued::SinceTheStart,
                Some(&mut retry_p2_events),
                Some(&mut retry_p2_broadcasts),
                &ldk.oracle(),
            )
            .await
            .unwrap();
            assert_eq!(retry_p2_broadcasts, vec![(id_phase2, op2)]);
            assert_eq!(
                kv.onchain_send(id_phase2)
                    .await
                    .unwrap()
                    .unwrap()
                    .pending_direct_bump(),
                None
            );
        });
    }

    pub(crate) fn send_with_splice(splice_id: UserSpliceId) -> OnchainSend {
        OnchainSend {
            attempt: attempt(splice_id),
            ..send(Recorded::Negotiating)
        }
    }

    pub(crate) fn direct_send_with_replaced_splice(
        replaced_splice: UserSpliceId,
        direct_version: u32,
    ) -> OnchainSend {
        OnchainSend {
            attempt: direct_attempt(direct_version),
            next_direct_version: direct_version + 1,
            replaced: vec![replaced_splice],
            ..send(Recorded::Negotiating)
        }
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "includes inline write-counting KV wrapper alongside Phase 1 and Phase 2 assertions"
    )]
    fn single_attempt_splice_negotiation_failed_phase1_writes_failed_activity_once_and_closes_send()
    {
        struct CountingActivityWrites {
            memory: Arc<Memory>,
            key: String,
            writes: Arc<AtomicUsize>,
        }

        impl tender_ldk_engine::lightning::util::persist::KVStoreSync for CountingActivityWrites {
            fn read(&self, p: &str, s: &str, k: &str) -> io::Result<Vec<u8>> {
                self.memory.read(p, s, k)
            }
            fn write(&self, p: &str, s: &str, k: &str, buf: Vec<u8>) -> io::Result<()> {
                if s == crate::kv::ACTIVITY_SECONDARY && k == self.key {
                    self.writes.fetch_add(1, Ordering::SeqCst);
                }
                self.memory.write(p, s, k, buf)
            }
            fn remove(&self, p: &str, s: &str, k: &str, lazy: bool) -> io::Result<()> {
                self.memory.remove(p, s, k, lazy)
            }
            fn list(&self, p: &str, s: &str) -> io::Result<Vec<String>> {
                self.memory.list(p, s)
            }
        }

        impl tender_ldk_engine::lightning::util::persist::PaginatedKVStoreSync for CountingActivityWrites {
            fn list_paginated(
                &self,
                p: &str,
                s: &str,
                token: Option<tender_ldk_engine::lightning::util::persist::PageToken>,
            ) -> io::Result<PaginatedListResponse> {
                self.memory.list_paginated(p, s, token)
            }
        }

        impl tender_ldk_engine::io::BatchKVStoreSync for CountingActivityWrites {
            fn write_batch(&self, ops: Vec<tender_ldk_engine::io::BatchOp>) -> io::Result<()> {
                let count = ops
                    .iter()
                    .filter(|op| {
                        matches!(
                            op,
                            tender_ldk_engine::io::BatchOp::Put {
                                secondary_namespace,
                                key,
                                ..
                            } if secondary_namespace == crate::kv::ACTIVITY_SECONDARY
                                && key == &self.key
                        )
                    })
                    .count();
                if count > 0 {
                    self.writes.fetch_add(count, Ordering::SeqCst);
                }
                self.memory.write_batch(ops)
            }
        }

        let memory = Arc::new(Memory::default());
        let writes = Arc::new(AtomicUsize::new(0));
        let key = ActivityId::OnchainSend(ID).to_string();
        let kv = KvStore::from_store(PaginatedKVStoreSyncWrapper(Arc::new(
            CountingActivityWrites {
                memory: Arc::clone(&memory),
                key,
                writes: Arc::clone(&writes),
            },
        )));
        let activity = ActivityStore::new(kv.clone());
        // Simulate Phase 1 while `SpliceNegotiationFailed` is still in `ChannelManager::pending_events`.
        let ldk_pending = Ldk {
            pending: vec![FIRST],
            ..Ldk::default()
        };

        block_on(async {
            let held = kv.onchain_sends.lock(ID).await;
            kv.write_onchain_send(&held, &send(Recorded::Negotiating))
                .await
                .unwrap();
            kv.onchain_sends.set_open(&held, true);
            kv.onchain_sends.accept(FIRST);

            let ended = Ended {
                user_splice_id: FIRST,
                why: OnchainSendFailure::PeerDisconnected,
            };
            let mut out_events = Vec::new();
            let mut out_broadcasts = Vec::new();
            let (settled, _) = kv
                .settle_held_send_with(
                    &activity,
                    &held,
                    send(Recorded::Negotiating),
                    Some(EndedAttempt::Splice(ended)),
                    Queued::SinceTheStart,
                    Observe::Collect(&mut out_events),
                    BroadcastMode::Defer(&mut out_broadcasts),
                    &ldk_pending.oracle(),
                )
                .await
                .unwrap();

            assert_eq!(
                settled.recorded,
                Recorded::Failed(OnchainSendFailure::PeerDisconnected)
            );
            assert_eq!(
                out_events,
                vec![OnchainSendEvent::Failed {
                    id: ID,
                    reason: OnchainSendFailure::PeerDisconnected,
                }]
            );
            assert!(!kv.onchain_sends.is_open(&held));
            assert_eq!(writes.load(Ordering::SeqCst), 1);

            let entry = activity
                .read_entry(ActivityId::OnchainSend(ID))
                .await
                .unwrap()
                .expect("os_<id> written in Phase 1");
            assert!(entry.finalized);
            assert!(matches!(
                entry.kind,
                ActivityKind::OnchainSend {
                    status: OnchainSendActivityStatus::Failed,
                    ..
                }
            ));
            drop(held);

            // Phase 2 settle_open_sends does zero additional KV writes for the closed send.
            let mut phase2_events = Vec::new();
            let ldk_drained = Ldk::default();
            kv.settle_open_sends_with(
                &activity,
                None,
                Queued::SinceTheStart,
                Some(&mut phase2_events),
                None,
                &ldk_drained.oracle(),
            )
            .await
            .unwrap();
            assert_eq!(phase2_events, []);
            assert_eq!(writes.load(Ordering::SeqCst), 1);
        });
    }

    #[test]
    fn splice_event_for_older_send_does_not_block_on_newer_sends_lock() {
        let (_, kv) = store();
        let older_id = OnchainSendId([0x41; 32]);
        let newer_id = OnchainSendId([0x42; 32]);
        let older_splice = UserSpliceId(41);
        let newer_splice = UserSpliceId(42);
        let older_send = OnchainSend {
            attempt: attempt(older_splice),
            ..send(Recorded::Negotiating)
        };
        let newer_send = OnchainSend {
            attempt: attempt(newer_splice),
            ..send(Recorded::Negotiating)
        };
        block_on(async {
            {
                let h = kv.onchain_sends.lock(older_id).await;
                kv.write_onchain_send(&h, &older_send).await.unwrap();
                kv.onchain_sends.set_open(&h, true);
            }
            let newer_lock = kv.onchain_sends.lock(newer_id).await;
            kv.write_onchain_send(&newer_lock, &newer_send)
                .await
                .unwrap();
            kv.onchain_sends.set_open(&newer_lock, true);

            // While newer_lock is held, locating older_splice must not block on newer_id's lock.
            let owner = tokio::time::timeout(
                std::time::Duration::from_millis(200),
                kv.onchain_send_of(older_splice),
            )
            .await
            .expect("onchain_send_of blocked on unrelated newer SendLock")
            .unwrap();
            assert_eq!(owner_id(owner), older_id);
            drop(newer_lock);
        });
    }

    fn owner_id(owner: Owner) -> OnchainSendId {
        match owner {
            Owner::Send(held, _) => held.id,
            Owner::NoneReadable { .. } => panic!("expected Owner::Send"),
        }
    }

    /// Drives one `change_asked_send_with` pending-direct transition under `BroadcastMode::Defer`
    /// for cross-module VSS `CellWriteFailed` testing.
    #[cfg(feature = "storage-vss")]
    pub(crate) async fn test_settle_pending_direct_with_defer(
        kv: &KvStore,
        activity: &ActivityStore,
        id: OnchainSendId,
        out_broadcasts: &mut Vec<(OnchainSendId, OnchainOperationId)>,
    ) -> Result<(), SettleError> {
        let op = direct_op(id, 0);
        let direct_negotiating = OnchainSend {
            attempt: direct_attempt(0),
            next_direct_version: 1,
            ..send(Recorded::Negotiating)
        };
        let held = kv.onchain_sends.lock(id).await;
        kv.write_onchain_send(&held, &direct_negotiating).await?;
        let prep = PreparedState::Found(PreparedOnchainTx {
            txid: txid(0xe7),
            amount_sats: 50_000,
            fee_sats: 700,
            feerate_sat_per_kwu: 500,
        });
        let ldk = Ldk {
            best_height: 100,
            prepared: HashMap::from([(op, Ok(prep))]),
            ..Ldk::default()
        };
        let mut events = Vec::new();
        kv.settle_held_send_with(
            activity,
            &held,
            direct_negotiating,
            None,
            Queued::SinceTheStart,
            Observe::Collect(&mut events),
            BroadcastMode::Defer(out_broadcasts),
            &ldk.oracle(),
        )
        .await?;
        Ok(())
    }

    #[test]
    fn fault_fail_on_send_batch_leaves_disk_unchanged_and_retries_cleanly() {
        let id = OnchainSendId([0x71; 32]);
        let op = direct_op(id, 0);
        let plan = crate::faults::parse(&format!("write tender/activity/os_{id} 1 fail")).unwrap();
        let memory = Arc::new(Memory::default());
        let faulty = crate::faults::FaultyStore::new(
            PaginatedKVStoreSyncWrapper(Arc::clone(&memory)),
            plan,
            None,
        )
        .unwrap();
        let kv = KvStore::from_store(faulty);
        let activity = ActivityStore::new(kv.clone());
        let direct_negotiating = OnchainSend {
            attempt: direct_attempt(0),
            next_direct_version: 1,
            ..send(Recorded::Negotiating)
        };
        let ldk = Ldk {
            best_height: 100,
            prepared: HashMap::from([(
                op,
                Ok(PreparedState::Found(PreparedOnchainTx {
                    txid: txid(0x71),
                    amount_sats: 50_000,
                    fee_sats: 700,
                    feerate_sat_per_kwu: 500,
                })),
            )]),
            ..Ldk::default()
        };

        block_on(async {
            let held = kv.onchain_sends.lock(id).await;
            kv.write_onchain_send(&held, &direct_negotiating)
                .await
                .unwrap();

            let mut out_events = Vec::new();
            let mut out_broadcasts = Vec::new();
            let err = kv
                .settle_held_send_with(
                    &activity,
                    &held,
                    direct_negotiating.clone(),
                    None,
                    Queued::SinceTheStart,
                    Observe::Collect(&mut out_events),
                    BroadcastMode::Defer(&mut out_broadcasts),
                    &ldk.oracle(),
                )
                .await
                .unwrap_err();
            assert!(matches!(err, SettleError::Kv(KvError::Io { .. })));
            assert_eq!(out_events, []);
            assert_eq!(out_broadcasts, []);
            assert_eq!(
                kv.onchain_send(id)
                    .await
                    .unwrap()
                    .unwrap()
                    .pending_direct_op_id(id),
                Some(op)
            );
            assert_eq!(
                activity
                    .read_entry(tender_core::activity::ActivityId::OnchainSend(id))
                    .await
                    .unwrap(),
                None
            );

            // Retry after the one-shot Fault::Fail commits both keys and captures broadcast + event.
            let mut retry_events = Vec::new();
            let mut retry_broadcasts = Vec::new();
            kv.settle_held_send_with(
                &activity,
                &held,
                direct_negotiating,
                None,
                Queued::SinceTheStart,
                Observe::Collect(&mut retry_events),
                BroadcastMode::Defer(&mut retry_broadcasts),
                &ldk.oracle(),
            )
            .await
            .unwrap();
            assert_eq!(retry_broadcasts, vec![(id, op)]);
            assert_eq!(
                retry_events,
                vec![OnchainSendEvent::Confirming {
                    id,
                    txid: txid(0x71),
                }]
            );
            assert_eq!(
                kv.onchain_send(id)
                    .await
                    .unwrap()
                    .unwrap()
                    .pending_direct_op_id(id),
                None
            );
        });
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "verifies FailAfter withholds broadcast/event on failure and recovers both on retry"
    )]
    fn fault_fail_after_withholds_broadcast_and_recovers_broadcast_and_failed_on_retry() {
        // Part A: direct send FailAfter commits Signed + os_<id>, keeps out_broadcasts empty,
        // and retry reads durable Signed and releases (id, op) once.
        let id_direct = OnchainSendId([0x72; 32]);
        let op = direct_op(id_direct, 0);
        let plan_a = crate::faults::parse(&format!(
            "write tender/activity/os_{id_direct} 1 fail-after"
        ))
        .unwrap();
        let kv_a = KvStore::from_store(
            crate::faults::FaultyStore::new(
                PaginatedKVStoreSyncWrapper(Arc::new(Memory::default())),
                plan_a,
                None,
            )
            .unwrap(),
        );
        let activity_a = ActivityStore::new(kv_a.clone());
        let direct_negotiating = OnchainSend {
            attempt: direct_attempt(0),
            next_direct_version: 1,
            ..send(Recorded::Negotiating)
        };
        let ldk_a = Ldk {
            best_height: 100,
            prepared: HashMap::from([(
                op,
                Ok(PreparedState::Found(PreparedOnchainTx {
                    txid: txid(0x72),
                    amount_sats: 50_000,
                    fee_sats: 700,
                    feerate_sat_per_kwu: 500,
                })),
            )]),
            ..Ldk::default()
        };

        block_on(async {
            activity_a.run_index_scan().await.unwrap();
            let held = kv_a.onchain_sends.lock(id_direct).await;
            kv_a.write_onchain_send(&held, &direct_negotiating)
                .await
                .unwrap();

            let mut out_events = Vec::new();
            let mut out_broadcasts = Vec::new();
            let err = kv_a
                .settle_held_send_with(
                    &activity_a,
                    &held,
                    direct_negotiating,
                    None,
                    Queued::SinceTheStart,
                    Observe::Collect(&mut out_events),
                    BroadcastMode::Defer(&mut out_broadcasts),
                    &ldk_a.oracle(),
                )
                .await
                .unwrap_err();
            assert!(matches!(err, SettleError::Kv(KvError::Io { .. })));
            // Never broadcast an unacknowledged prepared tx on the failed attempt.
            assert_eq!(out_broadcasts, []);
            assert_eq!(out_events, []);
            assert!(!activity_a.index_snapshot().await.index_ready);
            // Durable disk state already committed Signed.
            let on_disk = kv_a.onchain_send(id_direct).await.unwrap().unwrap();
            assert_eq!(on_disk.pending_direct_op_id(id_direct), None);
            assert!(kv_a.onchain_sends.is_open(&held));

            // Retry reads durable Signed state and releases BroadcastPrepared once.
            let mut retry_events = Vec::new();
            let mut retry_broadcasts = Vec::new();
            kv_a.settle_held_send_with(
                &activity_a,
                &held,
                on_disk.clone(),
                None,
                Queued::SinceTheStart,
                Observe::Collect(&mut retry_events),
                BroadcastMode::Defer(&mut retry_broadcasts),
                &ldk_a.oracle(),
            )
            .await
            .unwrap();
            assert_eq!(retry_broadcasts, vec![(id_direct, op)]);
            assert_eq!(
                retry_events,
                vec![OnchainSendEvent::Confirming {
                    id: id_direct,
                    txid: txid(0x72),
                }]
            );

            // Second retry does not duplicate the broadcast.
            let mut second_broadcasts = Vec::new();
            let mut second_events = Vec::new();
            kv_a.settle_held_send_with(
                &activity_a,
                &held,
                on_disk,
                None,
                Queued::SinceTheStart,
                Observe::Collect(&mut second_events),
                BroadcastMode::Defer(&mut second_broadcasts),
                &ldk_a.oracle(),
            )
            .await
            .unwrap();
            assert_eq!(second_broadcasts, []);
            assert_eq!(second_events, []);
        });

        // Part B: Failed transition hitting FailAfter keeps out_events empty on failure and
        // releases OnchainSendEvent::Failed once on retry.
        let id_fail = OnchainSendId([0x73; 32]);
        let plan_b =
            crate::faults::parse(&format!("write tender/activity/os_{id_fail} 1 fail-after"))
                .unwrap();
        let kv_b = KvStore::from_store(
            crate::faults::FaultyStore::new(
                PaginatedKVStoreSyncWrapper(Arc::new(Memory::default())),
                plan_b,
                None,
            )
            .unwrap(),
        );
        let activity_b = ActivityStore::new(kv_b.clone());
        let ldk_b = Ldk::default();
        block_on(async {
            let held = kv_b.onchain_sends.lock(id_fail).await;
            kv_b.write_onchain_send(&held, &send(Recorded::Negotiating))
                .await
                .unwrap();
            kv_b.onchain_sends.set_open(&held, true);
            kv_b.onchain_sends.accept(FIRST);
            let ended = Ended {
                user_splice_id: FIRST,
                why: OnchainSendFailure::PeerDisconnected,
            };

            let mut out_events = Vec::new();
            let mut out_broadcasts = Vec::new();
            let err = kv_b
                .settle_held_send_with(
                    &activity_b,
                    &held,
                    send(Recorded::Negotiating),
                    Some(EndedAttempt::Splice(ended)),
                    Queued::SinceTheStart,
                    Observe::Collect(&mut out_events),
                    BroadcastMode::Defer(&mut out_broadcasts),
                    &ldk_b.oracle(),
                )
                .await
                .unwrap_err();
            assert!(matches!(err, SettleError::Kv(KvError::Io { .. })));
            assert_eq!(out_events, []);
            let on_disk = kv_b.onchain_send(id_fail).await.unwrap().unwrap();
            assert_eq!(
                on_disk.recorded,
                Recorded::Failed(OnchainSendFailure::PeerDisconnected)
            );

            let mut retry_events = Vec::new();
            let mut retry_broadcasts = Vec::new();
            kv_b.settle_held_send_with(
                &activity_b,
                &held,
                on_disk.clone(),
                Some(EndedAttempt::Splice(ended)),
                Queued::SinceTheStart,
                Observe::Collect(&mut retry_events),
                BroadcastMode::Defer(&mut retry_broadcasts),
                &ldk_b.oracle(),
            )
            .await
            .unwrap();
            assert_eq!(
                retry_events,
                vec![OnchainSendEvent::Failed {
                    id: id_fail,
                    reason: OnchainSendFailure::PeerDisconnected,
                }]
            );
            assert!(!kv_b.onchain_sends.is_open(&held));
        });
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "defines cancellable batch store wrapper and tests post-commit cancellation recovery"
    )]
    fn cancelled_send_batch_after_commit_invalidates_activity_and_recovers_intent() {
        struct ParkAfterBatchCommit {
            committed: Arc<tokio::sync::Notify>,
            inner: Arc<Memory>,
            park_next: Arc<std::sync::atomic::AtomicBool>,
            release: Arc<tokio::sync::Notify>,
        }
        impl tender_ldk_engine::lightning::util::persist::KVStore for ParkAfterBatchCommit {
            fn read(
                &self,
                p: &str,
                s: &str,
                k: &str,
            ) -> impl Future<Output = io::Result<Vec<u8>>> + 'static + Send {
                let res = self.inner.read(p, s, k);
                async move { res }
            }
            fn write(
                &self,
                p: &str,
                s: &str,
                k: &str,
                buf: Vec<u8>,
            ) -> impl Future<Output = io::Result<()>> + 'static + Send {
                let res = self.inner.write(p, s, k, buf);
                async move { res }
            }
            fn remove(
                &self,
                p: &str,
                s: &str,
                k: &str,
                lazy: bool,
            ) -> impl Future<Output = io::Result<()>> + 'static + Send {
                let res = self.inner.remove(p, s, k, lazy);
                async move { res }
            }
            fn list(
                &self,
                p: &str,
                s: &str,
            ) -> impl Future<Output = io::Result<Vec<String>>> + 'static + Send {
                let res = self.inner.list(p, s);
                async move { res }
            }
        }
        impl tender_ldk_engine::lightning::util::persist::PaginatedKVStore for ParkAfterBatchCommit {
            fn list_paginated(
                &self,
                p: &str,
                s: &str,
                tok: Option<PageToken>,
            ) -> impl Future<Output = io::Result<PaginatedListResponse>> + 'static + Send
            {
                let res = tender_ldk_engine::lightning::util::persist::PaginatedKVStoreSync::list_paginated(
                    &*self.inner,
                    p,
                    s,
                    tok,
                );
                async move { res }
            }
        }
        impl tender_ldk_engine::io::BatchKVStore for ParkAfterBatchCommit {
            fn write_batch(
                &self,
                ops: Vec<BatchOp>,
            ) -> impl Future<Output = io::Result<()>> + 'static + Send {
                let park = self.park_next.swap(false, Ordering::SeqCst);
                let res = tender_ldk_engine::io::BatchKVStoreSync::write_batch(&*self.inner, ops);
                let committed = Arc::clone(&self.committed);
                let release = Arc::clone(&self.release);
                async move {
                    res?;
                    if park {
                        committed.notify_one();
                        release.notified().await;
                    }
                    Ok(())
                }
            }
        }

        let id = OnchainSendId([0x74; 32]);
        let op = direct_op(id, 0);
        let committed = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let park_next = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let kv = KvStore::from_store(ParkAfterBatchCommit {
            committed: Arc::clone(&committed),
            inner: Arc::new(Memory::default()),
            park_next: Arc::clone(&park_next),
            release: Arc::clone(&release),
        });
        let activity = ActivityStore::new(kv.clone());
        let direct_negotiating = OnchainSend {
            attempt: direct_attempt(0),
            next_direct_version: 1,
            ..send(Recorded::Negotiating)
        };
        let ldk = Ldk {
            best_height: 100,
            prepared: HashMap::from([(
                op,
                Ok(PreparedState::Found(PreparedOnchainTx {
                    txid: txid(0x74),
                    amount_sats: 50_000,
                    fee_sats: 700,
                    feerate_sat_per_kwu: 500,
                })),
            )]),
            ..Ldk::default()
        };

        block_on(async {
            activity.run_index_scan().await.unwrap();
            {
                let held = kv.onchain_sends.lock(id).await;
                kv.write_onchain_send(&held, &direct_negotiating)
                    .await
                    .unwrap();
            }

            park_next.store(true, Ordering::SeqCst);
            let kv_bg = kv.clone();
            let act_bg = activity.clone();
            let ldk_bg = ldk.clone();
            let handle = tokio::spawn(async move {
                let held = kv_bg.onchain_sends.lock(id).await;
                let mut events = Vec::new();
                let mut broadcasts = Vec::new();
                kv_bg
                    .settle_held_send_with(
                        &act_bg,
                        &held,
                        direct_negotiating,
                        None,
                        Queued::SinceTheStart,
                        Observe::Collect(&mut events),
                        BroadcastMode::Defer(&mut broadcasts),
                        &ldk_bg.oracle(),
                    )
                    .await
            });
            committed.notified().await;
            handle.abort();
            assert!(handle.await.unwrap_err().is_cancelled());

            // Activity index was invalidated and send stays open with its ambiguous intent.
            assert!(!activity.index_snapshot().await.index_ready);
            let mut retry_events = Vec::new();
            let mut retry_broadcasts = Vec::new();
            kv.settle_open_sends_with(
                &activity,
                None,
                Queued::SinceTheStart,
                Some(&mut retry_events),
                Some(&mut retry_broadcasts),
                &ldk.oracle(),
            )
            .await
            .unwrap();
            assert_eq!(retry_broadcasts, vec![(id, op)]);
            assert_eq!(
                retry_events,
                vec![OnchainSendEvent::Confirming {
                    id,
                    txid: txid(0x74),
                }]
            );
        });
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "covers finalized retry update, folded-row UpdateExistingOnly, and PreparedState::Corrupt ordering"
    )]
    fn modify_batch_preserves_finalized_retry_folded_row_and_corrupt_prepared_ordering() {
        struct FailAllActivityAndOptionalSend {
            fail_send_write: Arc<std::sync::atomic::AtomicBool>,
            memory: Arc<Memory>,
        }
        impl tender_ldk_engine::lightning::util::persist::KVStoreSync for FailAllActivityAndOptionalSend {
            fn read(&self, p: &str, s: &str, k: &str) -> io::Result<Vec<u8>> {
                if s == crate::kv::ACTIVITY_SECONDARY || s == crate::kv::ACTIVITY_META_SECONDARY {
                    return Err(io::Error::new(
                        io::ErrorKind::Other,
                        "activity must be skipped",
                    ));
                }
                self.memory.read(p, s, k)
            }
            fn write(&self, p: &str, s: &str, k: &str, buf: Vec<u8>) -> io::Result<()> {
                if s == crate::kv::ACTIVITY_SECONDARY || s == crate::kv::ACTIVITY_META_SECONDARY {
                    return Err(io::Error::new(
                        io::ErrorKind::Other,
                        "activity must be skipped",
                    ));
                }
                if s == ONCHAIN_PAYMENTS_SECONDARY && self.fail_send_write.load(Ordering::SeqCst) {
                    return Err(io::Error::new(io::ErrorKind::Other, "send write failed"));
                }
                self.memory.write(p, s, k, buf)
            }
            fn remove(&self, p: &str, s: &str, k: &str, lazy: bool) -> io::Result<()> {
                self.memory.remove(p, s, k, lazy)
            }
            fn list(&self, p: &str, s: &str) -> io::Result<Vec<String>> {
                self.memory.list(p, s)
            }
        }
        impl tender_ldk_engine::lightning::util::persist::PaginatedKVStoreSync
            for FailAllActivityAndOptionalSend
        {
            fn list_paginated(
                &self,
                p: &str,
                s: &str,
                tok: Option<PageToken>,
            ) -> io::Result<PaginatedListResponse> {
                self.memory.list_paginated(p, s, tok)
            }
        }
        impl tender_ldk_engine::io::BatchKVStoreSync for FailAllActivityAndOptionalSend {
            fn write_batch(&self, ops: Vec<BatchOp>) -> io::Result<()> {
                self.memory.write_batch(ops)
            }
        }

        // 1. Retrying a failed on-chain send updates its finalized os_<id> row.
        let (_, kv) = store();
        let activity = ActivityStore::new(kv.clone());
        let id_retry = OnchainSendId([0x75; 32]);
        let failed_send = send(Recorded::Failed(OnchainSendFailure::PeerDisconnected));
        let retry_send = OnchainSend {
            attempt: attempt(SECOND),
            replaced: vec![FIRST],
            recorded: Recorded::Negotiating,
            ..failed_send.clone()
        };
        block_on(async {
            activity::record_onchain_send(
                &activity,
                id_retry,
                &failed_send,
                &SendView::default(),
                OnchainSendWriteMode::Upsert,
                OnchainSendFinalization::Allow,
                10,
            )
            .await
            .unwrap();
            let before = activity
                .read_entry(tender_core::activity::ActivityId::OnchainSend(id_retry))
                .await
                .unwrap()
                .unwrap();
            assert!(before.finalized);

            activity::record_onchain_send_with_ops(
                &activity,
                id_retry,
                &retry_send,
                &SendView::default(),
                OnchainSendWriteMode::Upsert,
                OnchainSendFinalization::Defer,
                20,
                vec![write_onchain_send_op(id_retry, &retry_send)],
                PreCommitActivityFailure::CommitExtraOpsOnly,
            )
            .await
            .unwrap();
            let after = activity
                .read_entry(tender_core::activity::ActivityId::OnchainSend(id_retry))
                .await
                .unwrap()
                .unwrap();
            assert!(!after.finalized);
            assert_eq!(after.created_at_secs, 10);
            assert_eq!(
                kv.onchain_send(id_retry).await.unwrap().unwrap().recorded,
                Recorded::Negotiating
            );

            // 2. Closed send with folded/missing os_<id> row (UpdateExistingOnly) still commits extra_ops.
            let id_folded = OnchainSendId([0x76; 32]);
            let closed_send = send(Recorded::Failed(OnchainSendFailure::Refused));
            activity::record_onchain_send_with_ops(
                &activity,
                id_folded,
                &closed_send,
                &SendView::default(),
                OnchainSendWriteMode::UpdateExistingOnly,
                OnchainSendFinalization::Allow,
                30,
                vec![write_onchain_send_op(id_folded, &closed_send)],
                PreCommitActivityFailure::AbortBatch,
            )
            .await
            .unwrap();
            assert_eq!(
                kv.onchain_send(id_folded).await.unwrap().unwrap().recorded,
                Recorded::Failed(OnchainSendFailure::Refused)
            );
            assert_eq!(
                activity
                    .read_entry(tender_core::activity::ActivityId::OnchainSend(id_folded))
                    .await
                    .unwrap(),
                None
            );
        });

        // 3. PreparedState::Corrupt in change_asked_send_with: persists changed alone first,
        // captures Failed only after lone write succeeds, sets open=false, and skips activity.
        let id_corrupt = OnchainSendId([0x77; 32]);
        let op_corrupt = direct_op(id_corrupt, 0);
        let fail_send_write = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let memory_c = Arc::new(Memory::default());
        let kv_c = KvStore::from_store(PaginatedKVStoreSyncWrapper(Arc::new(
            FailAllActivityAndOptionalSend {
                fail_send_write: Arc::clone(&fail_send_write),
                memory: Arc::clone(&memory_c),
            },
        )));
        let activity_c = ActivityStore::new(kv_c.clone());
        let direct_negotiating = OnchainSend {
            attempt: direct_attempt(0),
            next_direct_version: 1,
            ..send(Recorded::Negotiating)
        };
        let ldk_corrupt = Ldk {
            best_height: 100,
            prepared: HashMap::from([(op_corrupt, Ok(PreparedState::Corrupt))]),
            ..Ldk::default()
        };

        block_on(async {
            let held = kv_c.onchain_sends.lock(id_corrupt).await;
            kv_c.write_onchain_send(&held, &direct_negotiating)
                .await
                .unwrap();
            kv_c.onchain_sends.set_open(&held, true);

            // When lone write fails: Failed event is NOT captured and send remains open.
            fail_send_write.store(true, Ordering::SeqCst);
            let mut failed_events = Vec::new();
            let err = kv_c
                .change_asked_send_with(
                    &activity_c,
                    &held,
                    direct_negotiating.clone(),
                    Observe::Collect(&mut failed_events),
                    BroadcastMode::Immediate,
                    &[],
                    &ldk_corrupt.oracle(),
                    |mut s, _| {
                        s.recorded = Recorded::Failed(OnchainSendFailure::Refused);
                        Some(s)
                    },
                )
                .await
                .unwrap_err();
            assert!(matches!(err, SettleError::Kv(KvError::Io { .. })));
            assert_eq!(failed_events, []);
            assert!(kv_c.onchain_sends.is_open(&held));

            // When lone write succeeds: persists changed, captures Failed, clears open, skips activity.
            fail_send_write.store(false, Ordering::SeqCst);
            let mut ok_events = Vec::new();
            let (out, view) = kv_c
                .change_asked_send_with(
                    &activity_c,
                    &held,
                    direct_negotiating,
                    Observe::Collect(&mut ok_events),
                    BroadcastMode::Immediate,
                    &[],
                    &ldk_corrupt.oracle(),
                    |mut s, _| {
                        s.recorded = Recorded::Failed(OnchainSendFailure::Refused);
                        Some(s)
                    },
                )
                .await
                .unwrap();
            assert_eq!(view.direct.prepared, PreparedState::Corrupt);
            assert_eq!(out.recorded, Recorded::Failed(OnchainSendFailure::Refused));
            assert_eq!(
                ok_events,
                vec![OnchainSendEvent::Failed {
                    id: id_corrupt,
                    reason: OnchainSendFailure::Refused,
                }]
            );
            assert!(!kv_c.onchain_sends.is_open(&held));
            assert_eq!(
                kv_c.onchain_send(id_corrupt)
                    .await
                    .unwrap()
                    .unwrap()
                    .recorded,
                Recorded::Failed(OnchainSendFailure::Refused)
            );
        });
    }
}
