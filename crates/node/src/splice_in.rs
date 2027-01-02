//! Spec 03, Addresses and deposits and Records and restarts: driving automatic splice-ins from
//! the wallet's event loop, tracking active `tender / splice_ins` records, and reacting to
//! discarded rounds and confirmed conflicts.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, SystemTimeError, UNIX_EPOCH};

use tender_core::activity::{FINALIZATION_DEPTH, SpliceInActivityStatus};
use tender_core::amount::Sat;
use tender_core::balance::SignedSplice;
use tender_core::fee_rate::{Bid, FeeRate, MaxSpliceInFeeRate};
use tender_core::receive::UnlockedSplice;
use tender_core::splice_in::{
    Channel as CoreChannel, Coin, Decision, HeldPart, LastHold, MaxSpliceInFeeShare, behind_bought,
    decide, fee_hold,
};
use tender_ldk_engine::bitcoin::secp256k1::PublicKey;
use tender_ldk_engine::bitcoin::{self, OutPoint, Txid};
use tender_ldk_engine::lightning::ln::channel_state::SpliceCandidateStatus;
use tender_ldk_engine::payment::{ConfirmationStatus, OnchainTxStatus, UnspentOutput};
use tender_ldk_engine::{
    ChannelDetails, Event, ExpectedSpliceInContribution, Node, NodeError, SpliceCandidate,
    SpliceContribution, SpliceDiscardReason, SpliceFailureReason, SpliceParameters, UserChannelId,
    UserSpliceId, WalletTxDelta,
};
use tokio::runtime::Handle;
use tokio::task::JoinError;

use crate::activity;
use crate::activity::{SpliceInFinalizePolicy, SpliceInRowUpdate};
use crate::activity_store::{
    ActivityStore, ActivityStoreError, CommitExtraOpsOnly, ModifyBatchError,
    PreCommitActivityFailure,
};
use crate::channels::ChannelState;
use crate::invoices::bought_open;
use crate::kv::{
    self, KvError, KvStore, RecordedContribution, SpliceInCandidate, SpliceInRecord,
    SpliceInRecordState,
};
use crate::onchain_sends::{SettleError, has_unrounded_send, node_oracle};
use crate::slot::{SpliceSlot, Starting, Starts};
use crate::splice_out::funding_fee_rate;

/// Why a splice-in failed.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum SpliceInFailure {
    /// LDK dropped a signed splice-in round before broadcast.
    Abandoned,
    CannotInitiateRbf,
    ChannelClosing,
    /// A channel close or confirmed conflict invalidated the signed splice-in.
    Conflicted,
    ContributionInvalid,
    /// The built splice-in contribution did not match what the wallet decided.
    ContributionMismatch,
    CounterpartyAborted,
    FeeRateTooLow,
    /// An unsigned splice-in record was orphaned across a daemon restart.
    Interrupted,
    LocallyCanceled,
    NegotiationError,
    PeerDisconnected,
    /// A sibling splice round locked and superseded the unconfirmed splice-in.
    Superseded,
    Unknown,
}

impl SpliceInFailure {
    /// The reason's name, in `snake_case`.
    pub const fn code(self) -> &'static str {
        match self {
            Self::Abandoned => "abandoned",
            Self::CannotInitiateRbf => "cannot_initiate_rbf",
            Self::ChannelClosing => "channel_closing",
            Self::Conflicted => "conflicted",
            Self::ContributionInvalid => "contribution_invalid",
            Self::ContributionMismatch => "contribution_mismatch",
            Self::CounterpartyAborted => "counterparty_aborted",
            Self::FeeRateTooLow => "fee_rate_too_low",
            Self::Interrupted => "interrupted",
            Self::LocallyCanceled => "locally_canceled",
            Self::NegotiationError => "negotiation_error",
            Self::PeerDisconnected => "peer_disconnected",
            Self::Superseded => "superseded",
            Self::Unknown => "unknown",
        }
    }
}

impl From<Option<&SpliceFailureReason>> for SpliceInFailure {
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

impl From<SpliceDiscardReason> for SpliceInFailure {
    fn from(reason: SpliceDiscardReason) -> Self {
        match reason {
            SpliceDiscardReason::Abandoned => Self::Abandoned,
            SpliceDiscardReason::ChannelClosed | SpliceDiscardReason::Conflicted => {
                Self::Conflicted
            }
            SpliceDiscardReason::Superseded => Self::Superseded,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SpliceInEvent {
    Confirmed { txid: Txid },
    Failed { reason: SpliceInFailure },
    Held { part: HeldPart },
    Started { txid: Txid },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct AmbiguousSpliceIn {
    event: SpliceInEvent,
    txid: Option<Txid>,
}

/// Transition intents held across ambiguous splice-in removal batch failures until a retry
/// observes the record already removed on disk.
#[derive(Clone, Default)]
pub(crate) struct AmbiguousSpliceIns(Arc<Mutex<HashMap<UserSpliceId, AmbiguousSpliceIn>>>);

impl AmbiguousSpliceIns {
    fn record(&self, id: UserSpliceId, entry: AmbiguousSpliceIn) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id, entry);
    }

    fn clear(&self, id: UserSpliceId) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id);
    }

    fn take_by_id(&self, id: UserSpliceId) -> Option<SpliceInEvent> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id)
            .map(|entry| entry.event)
    }

    fn take_absent_matching(
        &self,
        live_ids: &HashSet<UserSpliceId>,
        mut predicate: impl FnMut(&AmbiguousSpliceIn) -> bool,
    ) -> Vec<SpliceInEvent> {
        let mut map = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let matched: Vec<UserSpliceId> = map
            .iter()
            .filter(|(id, entry)| !live_ids.contains(id) && predicate(entry))
            .map(|(&id, _)| id)
            .collect();
        matched
            .into_iter()
            .filter_map(|id| map.remove(&id).map(|entry| entry.event))
            .collect()
    }
}

struct AmbiguousSpliceInGuard<'a> {
    committed: bool,
    entry: AmbiguousSpliceIn,
    id: UserSpliceId,
    store: &'a AmbiguousSpliceIns,
}

impl Drop for AmbiguousSpliceInGuard<'_> {
    fn drop(&mut self) {
        if !self.committed {
            self.store.record(self.id, self.entry);
        }
    }
}

fn map_splice_batch_err(id: UserSpliceId, err: ModifyBatchError) -> SpliceInStoreError {
    match err {
        ModifyBatchError::Activity(source) => SpliceInStoreError::Activity {
            source: Box::new(source),
            user_splice_id: id,
        },
        ModifyBatchError::BatchWrite(source) => SpliceInStoreError::Kv(source),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct SpliceInConfig {
    pub(crate) lsp: PublicKey,
    pub(crate) max_splice_in_fee_rate: MaxSpliceInFeeRate,
    pub(crate) max_splice_in_fee_share: MaxSpliceInFeeShare,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum SpliceInStoreError {
    #[error("recording splice-in {user_splice_id} in activity feed")]
    Activity {
        #[source]
        source: Box<ActivityStoreError>,
        user_splice_id: UserSpliceId,
    },
    #[error(transparent)]
    Kv(#[from] KvError),
}

impl From<SpliceInStoreError> for SpliceInError {
    fn from(err: SpliceInStoreError) -> Self {
        match err {
            SpliceInStoreError::Activity {
                source,
                user_splice_id,
            } => Self::Activity {
                source,
                user_splice_id,
            },
            SpliceInStoreError::Kv(err) => Self::Kv(err),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SpliceInError {
    #[error("recording splice-in {user_splice_id} in activity feed")]
    Activity {
        #[source]
        source: Box<ActivityStoreError>,
        user_splice_id: UserSpliceId,
    },
    #[error("reading the clock to decide on a splice-in")]
    Clock(#[source] SystemTimeError),
    #[error(
        "generated duplicate user_splice_id {user_splice_id} already present in tender/splice_ins"
    )]
    DuplicateSpliceId { user_splice_id: UserSpliceId },
    #[error("reading OS entropy for a splice-in id")]
    Entropy(#[source] getrandom::Error),
    #[error(transparent)]
    Kv(#[from] KvError),
    #[error(
        "listing LDK channels on SpliceNegotiated for tx {txid} (id {user_splice_id:?}): task did not finish"
    )]
    ListChannels {
        txid: Txid,
        user_splice_id: Option<UserSpliceId>,
        #[source]
        source: JoinError,
    },
    #[error("reconciling {} signed splice-in(s) for LSP {lsp}: task did not finish", txids.len())]
    ReconcileSigned {
        lsp: PublicKey,
        txids: Vec<Txid>,
        #[source]
        source: JoinError,
    },
    #[error("settling open sends on chain before deciding on a splice-in")]
    SettleOnchainSends(#[source] SettleError),
    #[error("snapshotting LDK node state for LSP {lsp}: task did not finish")]
    Snapshot {
        lsp: PublicKey,
        #[source]
        source: JoinError,
    },
    #[error(
        "calling splice_in_with_inputs on channel {user_channel_id} (id {user_splice_id}): task did not finish"
    )]
    SpliceIn {
        user_channel_id: UserChannelId,
        user_splice_id: UserSpliceId,
        #[source]
        source: JoinError,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ChannelTarget {
    pub(crate) user_channel_id: UserChannelId,
    pub(crate) counterparty_node_id: PublicKey,
}

impl From<&ChannelDetails> for ChannelTarget {
    fn from(channel: &ChannelDetails) -> Self {
        Self {
            user_channel_id: channel.user_channel_id,
            counterparty_node_id: channel.counterparty.node_id,
        }
    }
}

struct NodeSnapshot {
    channels: Vec<ChannelDetails>,
    has_negotiating_send: bool,
    has_open_bump_claims: bool,
    unspent: Vec<UnspentOutput>,
    funding_fee_rate: FeeRate,
    /// LDK's best block, which can trail the one `unspent` is synced to.
    tip: u32,
    /// Since the Unix epoch.
    now: Duration,
}

impl NodeSnapshot {
    /// The confirmations of `outpoint`, zero if it is no confirmed output of the wallet.
    fn confirmations(&self, outpoint: &OutPoint) -> u32 {
        self.unspent
            .iter()
            .find(|output| output.outpoint == *outpoint)
            .map_or(0, |output| match output.confirmation_status {
                ConfirmationStatus::Confirmed { height, .. } => {
                    self.tip.saturating_sub(height).saturating_add(1)
                }
                ConfirmationStatus::Unconfirmed => 0,
            })
    }
}

fn snapshot_node(
    node: &Node,
    negotiating_sends: &[UserSpliceId],
) -> Result<NodeSnapshot, SystemTimeError> {
    // Check round existence before reading channels so a round created between the two shows in
    // one of them.
    let has_negotiating_send = has_unrounded_send(negotiating_sends, |splice| {
        !node.splice_out_rounds(vec![splice]).is_empty()
    });
    let channels = node.list_channels();
    // After the channels: LDK's monitor creates a force-close's claims before it is delisted.
    let has_open_bump_claims = node.has_open_bump_claims();
    Ok(NodeSnapshot {
        channels,
        has_negotiating_send,
        has_open_bump_claims,
        unspent: node.onchain_payment().list_unspent(),
        funding_fee_rate: funding_fee_rate(node),
        tip: node.status().current_best_block.height,
        now: SystemTime::now().duration_since(UNIX_EPOCH)?,
    })
}

pub(crate) fn next_user_splice_id() -> Result<UserSpliceId, getrandom::Error> {
    let mut bytes = [0_u8; 16];
    loop {
        getrandom::fill(&mut bytes)?;
        let id = u128::from_be_bytes(bytes);
        if id != 0 {
            return Ok(UserSpliceId(id));
        }
    }
}

fn has_wallet_splice(channel: &ChannelDetails) -> bool {
    unlocked_splice(channel).is_some()
}

/// The txid and depth of `candidate` once signed, given the round of its channel that confirmed.
pub(crate) fn candidate_signed(
    candidate: &SpliceCandidate,
    confirmed: Option<(Txid, u32)>,
) -> Option<SignedSplice<Txid>> {
    let SpliceCandidateStatus::Negotiated { txid, .. } = candidate.status else {
        return None;
    };
    Some(SignedSplice {
        txid,
        confirmations: confirmed
            .filter(|(confirmed_txid, _)| *confirmed_txid == txid)
            .map_or(0, |(_, depth)| depth),
    })
}

/// The one of a splice's `rounds` to report: the confirmed one, else the last signed, else the
/// last.
pub(crate) fn reported_round<'a, R: Copy>(
    rounds: &[R],
    confirmed: Option<(Txid, u32)>,
    candidate: impl Fn(R) -> &'a SpliceCandidate,
) -> Option<R> {
    let txid = |round| candidate_signed(candidate(round), None).map(|signed| signed.txid);
    let find_last = |matches: &dyn Fn(Txid) -> bool| {
        rounds
            .iter()
            .copied()
            .rfind(|round| txid(*round).is_some_and(matches))
    };
    confirmed
        .and_then(|(confirmed, _)| find_last(&|txid| txid == confirmed))
        .or_else(|| find_last(&|_| true))
        .or_else(|| rounds.last().copied())
}

/// The wallet's splice `channel` has yet to lock, from LDK alone (spec 03, Records and restarts).
/// A splice only the LSP funds is not one.
pub(crate) fn unlocked_splice(channel: &ChannelDetails) -> Option<UnlockedSplice<Txid>> {
    let details = channel.splice_details.as_ref()?;
    let confirmed = details
        .confirmed_candidate
        .as_ref()
        .map(|candidate| (candidate.txid, candidate.confirmations));
    let ours: Vec<&SpliceCandidate> = details
        .candidates
        .iter()
        .filter(|candidate| candidate.contribution.is_some())
        .collect();
    let round = reported_round(&ours, confirmed, |candidate| candidate)?;
    Some(
        candidate_signed(round, confirmed)
            .map_or(UnlockedSplice::Negotiating, UnlockedSplice::Signed),
    )
}

pub(crate) fn channel_state(
    lsp: PublicKey,
    channels: &[ChannelDetails],
    records: &[SpliceInRecord],
    has_negotiating_send: bool,
    has_open_bump_claims: bool,
) -> (CoreChannel, Option<ChannelTarget>) {
    let Some(channel) = channels.iter().find(|channel| {
        channel.counterparty.node_id == lsp && ChannelState::from(*channel) == ChannelState::Usable
    }) else {
        return (CoreChannel::Unavailable, None);
    };
    let negotiating = has_negotiating_send
        || records
            .iter()
            .any(|record| matches!(record.state, SpliceInRecordState::Negotiating));
    if has_wallet_splice(channel) || negotiating || has_open_bump_claims {
        return (CoreChannel::Busy, None);
    }
    (CoreChannel::Ready, Some(channel.into()))
}

pub(crate) fn confirmed_unreserved_coins(unspent: &[UnspentOutput]) -> Vec<Coin<OutPoint>> {
    unspent
        .iter()
        .filter(|output| {
            !output.is_locked
                && matches!(
                    output.confirmation_status,
                    ConfirmationStatus::Confirmed { .. }
                )
        })
        .map(|output| Coin {
            id: output.outpoint,
            value: Sat(output.value_sats),
        })
        .collect()
}

fn contribution_from_splice(contribution: &SpliceContribution) -> Option<RecordedContribution> {
    match contribution.parameters {
        SpliceParameters::In { amount_sats } => Some(RecordedContribution {
            added: Sat(amount_sats),
            fee: Sat(contribution.estimated_fee_sats),
        }),
        SpliceParameters::Out { .. } => None,
    }
}

/// LDK's report of the wallet's contribution to `id`'s signed candidate `txid`.
fn find_contribution_in_channels(
    channels: &[ChannelDetails],
    id: UserSpliceId,
    txid: Txid,
) -> Option<RecordedContribution> {
    channels
        .iter()
        .filter_map(|channel| channel.splice_details.as_ref())
        .flat_map(|details| details.candidates.iter())
        .filter(|candidate| {
            matches!(
                candidate.status,
                SpliceCandidateStatus::AwaitingSignatures { txid: signed, .. }
                | SpliceCandidateStatus::Negotiated { txid: signed, .. }
                    if signed == txid
            )
        })
        .filter_map(|candidate| candidate.contribution.as_ref())
        .find(|contribution| contribution.user_splice_id == Some(id))
        .and_then(contribution_from_splice)
}

/// The one of a splice-in's candidates to report: the confirmed one, else the last signed.
pub(crate) fn reported_candidate(
    candidates: &[SpliceInCandidate],
    status_of: impl Fn(Txid) -> Option<OnchainTxStatus>,
) -> Option<&SpliceInCandidate> {
    candidates
        .iter()
        .find(|candidate| {
            matches!(
                status_of(candidate.txid),
                Some(OnchainTxStatus::Confirmed { .. })
            )
        })
        .or_else(|| candidates.last())
}

enum RecordLookup {
    Corrupt,
    Found(SpliceInRecord),
    Missing,
}

async fn read_splice_in_lookup(kv: &KvStore, id: UserSpliceId) -> Result<RecordLookup, KvError> {
    match kv.read_splice_in(id).await {
        Ok(Some(record)) => Ok(RecordLookup::Found(record)),
        Ok(None) => Ok(RecordLookup::Missing),
        Err(KvError::CorruptRecord {
            primary,
            secondary,
            key,
            source,
        }) => {
            log::warn!("passing over undecodable record {primary}/{secondary}/{key}: {source}");
            Ok(RecordLookup::Corrupt)
        }
        Err(error) => Err(error),
    }
}

async fn write_or_pass_over(kv: &KvStore, record: &SpliceInRecord) -> Result<(), KvError> {
    match kv.write_splice_in(record).await {
        Ok(()) => Ok(()),
        Err(KvError::CorruptRecord {
            primary,
            secondary,
            key,
            source,
        }) => {
            log::warn!("passing over undecodable record {primary}/{secondary}/{key}: {source}");
            Ok(())
        }
        Err(error) => Err(error),
    }
}

async fn remove_or_pass_over(kv: &KvStore, id: UserSpliceId) -> Result<(), KvError> {
    match kv.remove_splice_in(id).await {
        Ok(()) => Ok(()),
        Err(KvError::CorruptRecord {
            primary,
            secondary,
            key,
            source,
        }) => {
            log::warn!("passing over undecodable record {primary}/{secondary}/{key}: {source}");
            Ok(())
        }
        Err(error) => Err(error),
    }
}

/// A splice-in to start on `target`.
struct Start {
    target: ChannelTarget,
    included: Vec<Coin<OutPoint>>,
    max_fee: Sat,
    rate: FeeRate,
}

enum Decided {
    /// Nothing starts; the event is a fee hold that is new.
    Hold(Option<SpliceInEvent>),
    Start(Start),
}

async fn decide_on(
    kv: &KvStore,
    config: SpliceInConfig,
    snapshot: &NodeSnapshot,
    last_hold: &mut LastHold<OutPoint>,
) -> Result<Decided, SpliceInError> {
    let records = kv.list_splice_ins().await?.records;
    let (channel, target) = channel_state(
        config.lsp,
        &snapshot.channels,
        &records,
        snapshot.has_negotiating_send,
        snapshot.has_open_bump_claims,
    );
    let coins = confirmed_unreserved_coins(&snapshot.unspent);
    let bid = Bid::resolve(
        None,
        snapshot.funding_fee_rate,
        config.max_splice_in_fee_rate,
    );
    let decision = decide(
        channel,
        coins.iter().copied(),
        bid,
        config.max_splice_in_fee_share,
    );
    if let Some(part) = last_hold.observe(fee_hold(&decision, &coins, bid)) {
        return Ok(Decided::Hold(Some(SpliceInEvent::Held { part })));
    }
    let bought_open =
        matches!(decision, Decision::Start { .. }) && bought_open(kv, snapshot.now).await?;
    let decision = behind_bought(decision, bought_open, |outpoint| {
        snapshot.confirmations(outpoint)
    });
    Ok(match (decision, target) {
        (
            Decision::Start {
                included,
                max_fee,
                rate,
            },
            Some(target),
        ) => Decided::Start(Start {
            target,
            included,
            max_fee,
            rate,
        }),
        _ => Decided::Hold(None),
    })
}

#[derive(Clone, Debug)]
struct PendingPostStart {
    outcome: PostStartOutcome,
    user_splice_id: UserSpliceId,
}

#[derive(Clone, Debug)]
enum PostStartOutcome {
    ContributionBackfill(Option<RecordedContribution>),
    Refused { emit_event: Option<SpliceInEvent> },
}

enum PostStartStep {
    Finished(Option<SpliceInEvent>),
    None,
}

async fn finish_pending_post_start(
    kv: &KvStore,
    activity: &ActivityStore,
    pending: &mut Option<PendingPostStart>,
) -> Result<PostStartStep, SpliceInError> {
    let Some(PendingPostStart {
        outcome,
        user_splice_id,
    }) = pending.as_ref()
    else {
        return Ok(PostStartStep::None);
    };
    let user_splice_id = *user_splice_id;
    let outcome = outcome.clone();
    let _guard = kv.splice_in_lock.lock().await;
    let emit_event = match outcome {
        PostStartOutcome::ContributionBackfill(recorded) => {
            match read_splice_in_lookup(kv, user_splice_id).await? {
                RecordLookup::Found(mut live) => {
                    live.contribution = recorded.or(live.contribution);
                    let is_signed = matches!(live.state, SpliceInRecordState::Signed { .. });
                    if is_signed && let Some(recorded) = recorded {
                        activity::backfill_splice_in_contribution_with_ops(
                            activity,
                            user_splice_id,
                            recorded,
                            false,
                            activity::unix_now_secs(),
                            vec![kv::write_splice_in_op(&live)],
                            CommitExtraOpsOnly,
                        )
                        .await
                        .map_err(SpliceInError::Kv)?;
                    } else {
                        write_or_pass_over(kv, &live).await?;
                    }
                }
                RecordLookup::Missing => {
                    if let Some(recorded) = recorded {
                        activity::backfill_splice_in_contribution(
                            activity,
                            user_splice_id,
                            recorded,
                            true,
                            activity::unix_now_secs(),
                        )
                        .await
                        .map_err(|source| SpliceInError::Activity {
                            source: Box::new(source),
                            user_splice_id,
                        })?;
                    }
                }
                RecordLookup::Corrupt => {}
            }
            None
        }
        PostStartOutcome::Refused { emit_event } => {
            if matches!(
                read_splice_in_lookup(kv, user_splice_id).await?,
                RecordLookup::Found(SpliceInRecord {
                    state: SpliceInRecordState::Negotiating,
                    ..
                })
            ) {
                remove_or_pass_over(kv, user_splice_id).await?;
            }
            kv.splice_in_ambiguous.clear(user_splice_id);
            emit_event
        }
    };
    *pending = None;
    Ok(PostStartStep::Finished(emit_event))
}

#[expect(
    clippy::too_many_arguments,
    reason = "holds the full splice-in decision, locking, handover, and pending post-start flow"
)]
async fn drive_with_state<F, Fut>(
    kv: &KvStore,
    activity: &ActivityStore,
    config: SpliceInConfig,
    snapshot: NodeSnapshot,
    last_hold: &mut LastHold<OutPoint>,
    pending_post_start: &mut Option<PendingPostStart>,
    next_id: impl FnOnce() -> Result<UserSpliceId, SpliceInError>,
    start_splice: F,
) -> Result<Option<SpliceInEvent>, SpliceInError>
where
    F: FnOnce(
        ChannelTarget,
        FeeRate,
        Vec<OutPoint>,
        ExpectedSpliceInContribution,
        UserSpliceId,
    ) -> Fut,
    Fut: Future<Output = Result<Result<SpliceContribution, NodeError>, JoinError>>,
{
    if let PostStartStep::Finished(event) =
        finish_pending_post_start(kv, activity, pending_post_start).await?
    {
        return Ok(event);
    }
    let Start {
        target,
        included,
        max_fee,
        rate,
    } = match decide_on(kv, config, &snapshot, last_hold).await? {
        Decided::Hold(event) => return Ok(event),
        Decided::Start(start) => start,
    };
    let Some(total_input_sats) = included
        .iter()
        .try_fold(0_u64, |acc, coin| acc.checked_add(coin.value.0))
    else {
        log::warn!("splice-in included coin values overflow u64");
        return Ok(Some(SpliceInEvent::Failed {
            reason: SpliceInFailure::ContributionMismatch,
        }));
    };
    let expected = ExpectedSpliceInContribution {
        total_input_sats,
        max_fee_sats: max_fee.0,
    };
    let outpoints: Vec<OutPoint> = included.into_iter().map(|coin| coin.id).collect();
    let user_splice_id = next_id()?;
    {
        let _guard = kv.splice_in_lock.lock().await;
        if kv.read_splice_in(user_splice_id).await?.is_some() {
            return Err(SpliceInError::DuplicateSpliceId { user_splice_id });
        }
        let record = SpliceInRecord {
            user_splice_id,
            rate,
            contribution: None,
            state: SpliceInRecordState::Negotiating,
        };
        kv.write_splice_in(&record).await?;
    }
    let result = start_splice(target, rate, outpoints, expected, user_splice_id)
        .await
        .map_err(|source| SpliceInError::SpliceIn {
            user_channel_id: target.user_channel_id,
            user_splice_id,
            source,
        })?;
    let outcome = match result {
        Ok(contribution) => {
            PostStartOutcome::ContributionBackfill(contribution_from_splice(&contribution))
        }
        Err(NodeError::SpliceContributionMismatch) => {
            log::warn!(
                "splice_in_with_inputs refused {user_splice_id}: contribution did not match \
                 expected total {} sat and max fee {} sat at {rate}",
                expected.total_input_sats,
                expected.max_fee_sats,
            );
            PostStartOutcome::Refused {
                emit_event: Some(SpliceInEvent::Failed {
                    reason: SpliceInFailure::ContributionMismatch,
                }),
            }
        }
        Err(error) => {
            log::warn!("splice_in_with_inputs refused for {user_splice_id}: {error}");
            PostStartOutcome::Refused { emit_event: None }
        }
    };
    *pending_post_start = Some(PendingPostStart {
        outcome,
        user_splice_id,
    });
    match finish_pending_post_start(kv, activity, pending_post_start).await? {
        PostStartStep::Finished(event) => Ok(event),
        PostStartStep::None => Ok(None),
    }
}

#[cfg(test)]
async fn drive_with_activity<F, Fut>(
    kv: &KvStore,
    activity: &ActivityStore,
    config: SpliceInConfig,
    snapshot: NodeSnapshot,
    last_hold: &mut LastHold<OutPoint>,
    next_id: impl FnOnce() -> Result<UserSpliceId, SpliceInError>,
    start_splice: F,
) -> Result<Option<SpliceInEvent>, SpliceInError>
where
    F: FnOnce(
        ChannelTarget,
        FeeRate,
        Vec<OutPoint>,
        ExpectedSpliceInContribution,
        UserSpliceId,
    ) -> Fut,
    Fut: Future<Output = Result<Result<SpliceContribution, NodeError>, JoinError>>,
{
    let mut pending = None;
    drive_with_state(
        kv,
        activity,
        config,
        snapshot,
        last_hold,
        &mut pending,
        next_id,
        start_splice,
    )
    .await
}

#[cfg(test)]
async fn drive_with<F, Fut>(
    kv: &KvStore,
    config: SpliceInConfig,
    snapshot: NodeSnapshot,
    last_hold: &mut LastHold<OutPoint>,
    next_id: impl FnOnce() -> Result<UserSpliceId, SpliceInError>,
    start_splice: F,
) -> Result<Option<SpliceInEvent>, SpliceInError>
where
    F: FnOnce(
        ChannelTarget,
        FeeRate,
        Vec<OutPoint>,
        ExpectedSpliceInContribution,
        UserSpliceId,
    ) -> Fut,
    Fut: Future<Output = Result<Result<SpliceContribution, NodeError>, JoinError>>,
{
    drive_with_activity(
        kv,
        &ActivityStore::new(kv.clone()),
        config,
        snapshot,
        last_hold,
        next_id,
        start_splice,
    )
    .await
}

/// The automatic splice-ins' driver: its settings, and what it keeps between decisions.
pub(crate) struct Driver {
    pub(crate) config: SpliceInConfig,
    last_hold: LastHold<OutPoint>,
    pending_post_start: Option<PendingPostStart>,
    starts: Starts,
}

impl Driver {
    pub(crate) fn new(config: SpliceInConfig, slot: SpliceSlot) -> Self {
        Self {
            config,
            last_hold: LastHold::default(),
            pending_post_start: None,
            starts: Starts::new(slot),
        }
    }

    /// The slot for a splice-in that [`drive`] found due while the slot was taken, to pass to
    /// [`start`]; pending while there is none. Once polled, it goes before later buys, and dropping
    /// it keeps that place.
    pub(crate) async fn queued(&mut self) -> Starting {
        self.starts.queued().await
    }
}

/// The slot for a splice-in that is due by `snapshot` and the invoices recorded so far. `None` when
/// none is, with the event of a new fee hold, or when the slot is taken, which queues the start.
async fn due_with(
    kv: &KvStore,
    snapshot: &NodeSnapshot,
    driver: &mut Driver,
) -> Result<(Option<Starting>, Option<SpliceInEvent>), SpliceInError> {
    // A bought invoice read without the slot is conservative: Phase 1 may remove a paid one
    // concurrently, and a buy may record a new one, so `start` reads open invoices again under the
    // splice slot.
    let decided = decide_on(kv, driver.config, snapshot, &mut driver.last_hold).await?;
    Ok(match decided {
        Decided::Hold(event) => (None, event),
        Decided::Start(_) => (driver.starts.try_start(), None),
    })
}

async fn snapshot(
    node: &Arc<Node>,
    kv: &KvStore,
    activity: &ActivityStore,
    lsp: PublicKey,
) -> Result<NodeSnapshot, SpliceInError> {
    let negotiating_sends = kv
        .settle_other_negotiating_onchain_sends(activity, None, &node_oracle(node))
        .await
        .map_err(SpliceInError::SettleOnchainSends)?;
    let node = Arc::clone(node);
    Handle::current()
        .spawn_blocking(move || snapshot_node(&node, &negotiating_sends))
        .await
        .map_err(|source| SpliceInError::Snapshot { lsp, source })?
        .map_err(SpliceInError::Clock)
}

/// Spec 03, Addresses and deposits: decides and starts a splice-in if ready. Spec 03, Events:
/// raises a fee hold only when it differs from the last.
pub(crate) async fn drive(
    node: &Arc<Node>,
    kv: &KvStore,
    activity: &ActivityStore,
    driver: &mut Driver,
) -> Result<Option<SpliceInEvent>, SpliceInError> {
    if let PostStartStep::Finished(event) =
        finish_pending_post_start(kv, activity, &mut driver.pending_post_start).await?
    {
        return Ok(event);
    }
    let decided_on = snapshot(node, kv, activity, driver.config.lsp).await?;
    match due_with(kv, &decided_on, driver).await? {
        (None, event) => Ok(event),
        (Some(starting), _) => start(node, kv, activity, driver, starting).await,
    }
}

/// Decides again, now that no buy or send can overlap, and starts a splice-in if one is still due.
pub(crate) async fn start(
    node: &Arc<Node>,
    kv: &KvStore,
    activity: &ActivityStore,
    driver: &mut Driver,
    _starting: Starting,
) -> Result<Option<SpliceInEvent>, SpliceInError> {
    if let PostStartStep::Finished(event) =
        finish_pending_post_start(kv, activity, &mut driver.pending_post_start).await?
    {
        return Ok(event);
    }
    let snapshot = snapshot(node, kv, activity, driver.config.lsp).await?;
    let node_for_splice = Arc::clone(node);
    drive_with_state(
        kv,
        activity,
        driver.config,
        snapshot,
        &mut driver.last_hold,
        &mut driver.pending_post_start,
        || next_user_splice_id().map_err(SpliceInError::Entropy),
        move |target, rate, outpoints, expected, user_splice_id| {
            let ldk_rate = bitcoin::FeeRate::from_sat_per_kwu(rate.sat_per_kwu());
            Handle::current().spawn_blocking(move || {
                node_for_splice.splice_in_with_inputs(
                    &target.user_channel_id,
                    target.counterparty_node_id,
                    outpoints,
                    Some(ldk_rate),
                    Some(ldk_rate),
                    Some(expected),
                    user_splice_id,
                )
            })
        },
    )
    .await
}

struct NegotiatedNodeSnapshot {
    best_height: u32,
    contribution: Option<RecordedContribution>,
    tx_delta: Option<WalletTxDelta>,
    tx_status: Option<OnchainTxStatus>,
}

async fn on_splice_negotiated_locked(
    kv: &KvStore,
    activity: &ActivityStore,
    user_splice_id: Option<UserSpliceId>,
    txid: Txid,
    read_node: impl FnOnce(UserSpliceId) -> NegotiatedNodeSnapshot,
    out_events: &mut Vec<SpliceInEvent>,
) -> Result<(), SpliceInStoreError> {
    let Some(id) = user_splice_id else {
        return Ok(());
    };
    let RecordLookup::Found(mut record) = read_splice_in_lookup(kv, id).await? else {
        return Ok(());
    };
    let snap = read_node(id);
    let mut candidates = if let SpliceInRecordState::Signed { candidates } = record.state {
        candidates
    } else {
        Vec::new()
    };
    let contribution = if let Some(known) = candidates.iter_mut().find(|known| known.txid == txid) {
        // A replayed event can find the channel no longer listing what it once did.
        known.contribution = snap.contribution.or(known.contribution);
        known.contribution
    } else {
        candidates.push(SpliceInCandidate {
            txid,
            contribution: snap.contribution,
        });
        snap.contribution
    };
    record.state = SpliceInRecordState::Signed { candidates };
    activity::record_splice_in_signed_with_ops(
        activity,
        id,
        contribution.or(record.contribution),
        txid,
        snap.tx_status,
        snap.tx_delta,
        snap.best_height,
        SpliceInRowUpdate::UpsertUnfinalized,
        activity::unix_now_secs(),
        vec![kv::write_splice_in_op(&record)],
        PreCommitActivityFailure::AbortBatch,
    )
    .await
    .map_err(|err| map_splice_batch_err(id, err))?;
    out_events.push(SpliceInEvent::Started { txid });
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "keeps splice-in negotiated inputs together across persistence and activity recording"
)]
async fn on_splice_negotiated_with(
    kv: &KvStore,
    activity: &ActivityStore,
    user_splice_id: Option<UserSpliceId>,
    txid: Txid,
    tx_status: Option<OnchainTxStatus>,
    tx_delta: Option<WalletTxDelta>,
    best_height: u32,
    find_contribution: impl FnOnce(UserSpliceId) -> Option<RecordedContribution>,
) -> Result<Option<SpliceInEvent>, SpliceInStoreError> {
    let _guard = kv.splice_in_lock.lock().await;
    let mut events = Vec::new();
    on_splice_negotiated_locked(
        kv,
        activity,
        user_splice_id,
        txid,
        |id| NegotiatedNodeSnapshot {
            best_height,
            contribution: find_contribution(id),
            tx_delta,
            tx_status,
        },
        &mut events,
    )
    .await?;
    Ok(events.pop())
}

async fn on_splice_negotiation_failed_locked(
    kv: &KvStore,
    activity: &ActivityStore,
    user_splice_id: Option<UserSpliceId>,
    reason: Option<&SpliceFailureReason>,
    out_events: &mut Vec<SpliceInEvent>,
) -> Result<(), SpliceInStoreError> {
    let Some(id) = user_splice_id else {
        return Ok(());
    };
    let record = match read_splice_in_lookup(kv, id).await? {
        RecordLookup::Corrupt => return Ok(()),
        RecordLookup::Found(record) => record,
        RecordLookup::Missing => {
            if let Some(event) = kv.splice_in_ambiguous.take_by_id(id) {
                out_events.push(event);
            }
            return Ok(());
        }
    };
    match reason {
        Some(SpliceFailureReason::CounterpartyAborted { msg }) => {
            log::warn!("splice-in {id} aborted by counterparty: {msg}");
        }
        Some(SpliceFailureReason::NegotiationError { msg }) => {
            log::warn!("splice-in {id} failed negotiation: {msg}");
        }
        _ => {}
    }
    // A fee bump that fails to negotiate leaves the signed candidates able to confirm.
    if matches!(record.state, SpliceInRecordState::Signed { .. }) {
        log::warn!("splice-in {id} keeps its signed candidates after a failed fee bump");
        return Ok(());
    }
    let event = SpliceInEvent::Failed {
        reason: SpliceInFailure::from(reason),
    };
    let mut guard = AmbiguousSpliceInGuard {
        committed: false,
        entry: AmbiguousSpliceIn { event, txid: None },
        id,
        store: &kv.splice_in_ambiguous,
    };
    if record.contribution.is_some() {
        activity::record_splice_in_failed_with_ops(
            activity,
            id,
            record.contribution,
            None,
            SpliceInActivityStatus::Failed,
            activity::unix_now_secs(),
            vec![kv::remove_splice_in_op(id)],
            PreCommitActivityFailure::AbortBatch,
        )
        .await
        .map_err(|err| map_splice_batch_err(id, err))?;
    } else {
        kv.write_batch_kv(vec![kv::remove_splice_in_op(id)]).await?;
    }
    guard.committed = true;
    drop(guard);
    kv.splice_in_ambiguous.clear(id);
    out_events.push(event);
    Ok(())
}

async fn on_splice_negotiation_failed_with(
    kv: &KvStore,
    activity: &ActivityStore,
    user_splice_id: Option<UserSpliceId>,
    reason: Option<&SpliceFailureReason>,
) -> Result<Option<SpliceInEvent>, SpliceInStoreError> {
    let _guard = kv.splice_in_lock.lock().await;
    let mut events = Vec::new();
    on_splice_negotiation_failed_locked(kv, activity, user_splice_id, reason, &mut events).await?;
    Ok(events.pop())
}

#[expect(
    clippy::too_many_lines,
    reason = "handles discard lookup, ambiguous recovery, candidate replacement, and terminal removal batching"
)]
async fn on_splice_discarded_locked(
    kv: &KvStore,
    activity: &ActivityStore,
    user_splice_id: Option<UserSpliceId>,
    txid: Option<Txid>,
    reason: SpliceDiscardReason,
    read_views: impl FnOnce(&[SpliceInRecord]) -> SignedViews,
    out_events: &mut Vec<SpliceInEvent>,
) -> Result<(), SpliceInStoreError> {
    let records = match (user_splice_id, txid) {
        (Some(id), _) => match read_splice_in_lookup(kv, id).await? {
            RecordLookup::Corrupt => Vec::new(),
            RecordLookup::Found(record) => vec![record],
            RecordLookup::Missing => {
                if let Some(event) = kv.splice_in_ambiguous.take_by_id(id) {
                    out_events.push(event);
                }
                Vec::new()
            }
        },
        (None, Some(target)) => {
            let all_records = kv.list_splice_ins().await?.records;
            let live_ids: HashSet<UserSpliceId> =
                all_records.iter().map(|r| r.user_splice_id).collect();
            out_events.extend(
                kv.splice_in_ambiguous
                    .take_absent_matching(&live_ids, |entry| {
                        entry.txid == Some(target)
                            && matches!(entry.event, SpliceInEvent::Failed { .. })
                    }),
            );
            all_records
                .into_iter()
                .filter(|record| match &record.state {
                    SpliceInRecordState::Negotiating => false,
                    SpliceInRecordState::Signed { candidates } => {
                        candidates.iter().any(|c| c.txid == target)
                    }
                })
                .collect()
        }
        (None, None) => Vec::new(),
    };
    if records.is_empty() {
        return Ok(());
    }
    let seen = read_views(&records);
    let best_height = seen.best_height;
    let now_secs = activity::unix_now_secs();
    for mut record in records {
        let id = record.user_splice_id;
        let (contribution, discarded) = match &mut record.state {
            SpliceInRecordState::Negotiating if user_splice_id.is_some() => {
                (record.contribution, txid)
            }
            SpliceInRecordState::Negotiating => continue,
            SpliceInRecordState::Signed { candidates } => {
                let Some(discarded) = txid else {
                    log::warn!("splice-in {id}: a discard that names no txid is passed over");
                    continue;
                };
                let Some(position) = candidates.iter().position(|c| c.txid == discarded) else {
                    continue;
                };
                let removed = candidates.remove(position);
                if let Some(reported) = reported_candidate(candidates, |txid| seen.of(txid).status)
                {
                    let view = seen.of(reported.txid);
                    activity::record_splice_in_signed_with_ops(
                        activity,
                        id,
                        reported.contribution.or(record.contribution),
                        reported.txid,
                        view.status,
                        view.delta,
                        best_height,
                        SpliceInRowUpdate::UpdateExisting(SpliceInFinalizePolicy::Never),
                        now_secs,
                        vec![kv::write_splice_in_op(&record)],
                        PreCommitActivityFailure::AbortBatch,
                    )
                    .await
                    .map_err(|err| map_splice_batch_err(id, err))?;
                    continue;
                }
                (
                    removed.contribution.or(record.contribution),
                    Some(discarded),
                )
            }
        };
        let event = SpliceInEvent::Failed {
            reason: SpliceInFailure::from(reason),
        };
        let mut guard = AmbiguousSpliceInGuard {
            committed: false,
            entry: AmbiguousSpliceIn {
                event,
                txid: discarded,
            },
            id,
            store: &kv.splice_in_ambiguous,
        };
        activity::record_splice_in_failed_with_ops(
            activity,
            id,
            contribution,
            discarded,
            activity::splice_discard_status(reason),
            now_secs,
            vec![kv::remove_splice_in_op(id)],
            PreCommitActivityFailure::AbortBatch,
        )
        .await
        .map_err(|err| map_splice_batch_err(id, err))?;
        guard.committed = true;
        drop(guard);
        kv.splice_in_ambiguous.clear(id);
        out_events.push(event);
    }
    Ok(())
}

async fn on_splice_discarded_with(
    kv: &KvStore,
    activity: &ActivityStore,
    user_splice_id: Option<UserSpliceId>,
    txid: Option<Txid>,
    reason: SpliceDiscardReason,
    best_height: u32,
    view: impl Fn(Txid) -> SignedTxView,
) -> Result<Vec<SpliceInEvent>, SpliceInStoreError> {
    let _guard = kv.splice_in_lock.lock().await;
    let mut events = Vec::new();
    on_splice_discarded_locked(
        kv,
        activity,
        user_splice_id,
        txid,
        reason,
        |records| {
            let views = records
                .iter()
                .filter_map(|record| match &record.state {
                    SpliceInRecordState::Negotiating => None,
                    SpliceInRecordState::Signed { candidates } => Some(candidates),
                })
                .flatten()
                .map(|c| (c.txid, view(c.txid)))
                .collect();
            SignedViews { best_height, views }
        },
        &mut events,
    )
    .await?;
    Ok(events)
}

async fn on_channel_ready_locked(
    kv: &KvStore,
    activity: &ActivityStore,
    funding_txid: Option<Txid>,
    read_tx: impl FnOnce(Txid) -> (Option<OnchainTxStatus>, Option<WalletTxDelta>, u32),
    out_events: &mut Vec<SpliceInEvent>,
) -> Result<(), SpliceInStoreError> {
    let Some(funding_txid) = funding_txid else {
        return Ok(());
    };
    let records = kv.list_splice_ins().await?.records;
    let live_ids: HashSet<UserSpliceId> = records.iter().map(|r| r.user_splice_id).collect();
    out_events.extend(
        kv.splice_in_ambiguous
            .take_absent_matching(&live_ids, |entry| {
                entry.txid == Some(funding_txid)
                    && matches!(entry.event, SpliceInEvent::Confirmed { .. })
            }),
    );
    if records.is_empty() {
        return Ok(());
    }
    let (tx_status, tx_delta, best_height) = read_tx(funding_txid);
    let now_secs = activity::unix_now_secs();
    for record in records {
        let SpliceInRecordState::Signed { candidates } = &record.state else {
            continue;
        };
        if let Some(locked) = candidates.iter().find(|c| c.txid == funding_txid) {
            let id = record.user_splice_id;
            let event = SpliceInEvent::Confirmed { txid: funding_txid };
            let mut guard = AmbiguousSpliceInGuard {
                committed: false,
                entry: AmbiguousSpliceIn {
                    event,
                    txid: Some(funding_txid),
                },
                id,
                store: &kv.splice_in_ambiguous,
            };
            activity::record_splice_in_signed_with_ops(
                activity,
                id,
                locked.contribution.or(record.contribution),
                funding_txid,
                tx_status.clone(),
                tx_delta,
                best_height,
                SpliceInRowUpdate::UpdateExisting(SpliceInFinalizePolicy::AllowAll),
                now_secs,
                vec![kv::remove_splice_in_op(id)],
                PreCommitActivityFailure::AbortBatch,
            )
            .await
            .map_err(|err| map_splice_batch_err(id, err))?;
            guard.committed = true;
            drop(guard);
            kv.splice_in_ambiguous.clear(id);
            out_events.push(event);
        }
    }
    Ok(())
}

async fn on_channel_ready_with(
    kv: &KvStore,
    activity: &ActivityStore,
    funding_txid: Option<Txid>,
    tx_status: Option<OnchainTxStatus>,
    tx_delta: Option<WalletTxDelta>,
    best_height: u32,
) -> Result<Vec<SpliceInEvent>, SpliceInStoreError> {
    let _guard = kv.splice_in_lock.lock().await;
    let mut events = Vec::new();
    on_channel_ready_locked(
        kv,
        activity,
        funding_txid,
        |_| (tx_status, tx_delta, best_height),
        &mut events,
    )
    .await?;
    Ok(events)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SignedOutcome {
    Conflicted,
    Locked,
    Pending,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct SignedTxView {
    delta: Option<WalletTxDelta>,
    outcome: SignedOutcome,
    status: Option<OnchainTxStatus>,
}

impl SignedTxView {
    /// A transaction the node was not asked about.
    const fn unseen() -> Self {
        Self {
            delta: None,
            outcome: SignedOutcome::Pending,
            status: None,
        }
    }
}

/// What the node knows of every signed candidate on record.
#[derive(Default)]
struct SignedViews {
    best_height: u32,
    views: Vec<(Txid, SignedTxView)>,
}

impl SignedViews {
    fn of(&self, txid: Txid) -> SignedTxView {
        self.views
            .iter()
            .find_map(|(known, view)| (*known == txid).then(|| view.clone()))
            .unwrap_or_else(SignedTxView::unseen)
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "classifies signed candidates and batches terminal removal or status updates with ambiguous guards"
)]
async fn reconcile_signed_records_into(
    kv: &KvStore,
    activity: &ActivityStore,
    records: &[SpliceInRecord],
    best_height: u32,
    mut classify: impl FnMut(Txid) -> SignedTxView,
    out_events: &mut Vec<SpliceInEvent>,
) -> Result<(), SpliceInStoreError> {
    let now_secs = activity::unix_now_secs();
    for record in records {
        let SpliceInRecordState::Signed { candidates } = &record.state else {
            continue;
        };
        let id = record.user_splice_id;
        let views: Vec<(Txid, SignedTxView)> = candidates
            .iter()
            .map(|candidate| (candidate.txid, classify(candidate.txid)))
            .collect();
        let view_of = |txid| {
            views
                .iter()
                .find_map(|(known, view)| (*known == txid).then(|| view.clone()))
                .unwrap_or_else(SignedTxView::unseen)
        };
        let locked = candidates
            .iter()
            .find(|c| view_of(c.txid).outcome == SignedOutcome::Locked);
        let all_conflicted = candidates
            .iter()
            .all(|c| view_of(c.txid).outcome == SignedOutcome::Conflicted);
        if let Some(last) = candidates.last()
            && all_conflicted
        {
            let event = SpliceInEvent::Failed {
                reason: SpliceInFailure::Conflicted,
            };
            let mut guard = AmbiguousSpliceInGuard {
                committed: false,
                entry: AmbiguousSpliceIn {
                    event,
                    txid: Some(last.txid),
                },
                id,
                store: &kv.splice_in_ambiguous,
            };
            activity::record_splice_in_failed_with_ops(
                activity,
                id,
                last.contribution.or(record.contribution),
                Some(last.txid),
                SpliceInActivityStatus::Conflicted,
                now_secs,
                vec![kv::remove_splice_in_op(id)],
                PreCommitActivityFailure::AbortBatch,
            )
            .await
            .map_err(|err| map_splice_batch_err(id, err))?;
            guard.committed = true;
            drop(guard);
            kv.splice_in_ambiguous.clear(id);
            out_events.push(event);
            continue;
        }
        let Some(reported) =
            locked.or_else(|| reported_candidate(candidates, |txid| view_of(txid).status))
        else {
            continue;
        };
        let view = view_of(reported.txid);
        // A confirmed splice-in on a channel that closed before locking never becomes `Locked`,
        // so it must finalise here; a conflicted candidate can still lose to another.
        let update = SpliceInRowUpdate::UpdateExisting(if locked.is_some() {
            SpliceInFinalizePolicy::AllowAll
        } else {
            SpliceInFinalizePolicy::ConfirmedOnly
        });
        if locked.is_some() {
            let event = SpliceInEvent::Confirmed {
                txid: reported.txid,
            };
            let mut guard = AmbiguousSpliceInGuard {
                committed: false,
                entry: AmbiguousSpliceIn {
                    event,
                    txid: Some(reported.txid),
                },
                id,
                store: &kv.splice_in_ambiguous,
            };
            activity::record_splice_in_signed_with_ops(
                activity,
                id,
                reported.contribution.or(record.contribution),
                reported.txid,
                view.status,
                view.delta,
                best_height,
                update,
                now_secs,
                vec![kv::remove_splice_in_op(id)],
                PreCommitActivityFailure::AbortBatch,
            )
            .await
            .map_err(|err| map_splice_batch_err(id, err))?;
            guard.committed = true;
            drop(guard);
            kv.splice_in_ambiguous.clear(id);
            out_events.push(event);
        } else {
            activity::record_splice_in_signed_with_ops(
                activity,
                id,
                reported.contribution.or(record.contribution),
                reported.txid,
                view.status,
                view.delta,
                best_height,
                update,
                now_secs,
                Vec::new(),
                PreCommitActivityFailure::AbortBatch,
            )
            .await
            .map_err(|err| map_splice_batch_err(id, err))?;
        }
    }
    Ok(())
}

#[cfg(test)]
async fn reconcile_signed_records(
    kv: &KvStore,
    activity: &ActivityStore,
    records: &[SpliceInRecord],
    best_height: u32,
    classify: impl FnMut(Txid) -> SignedTxView,
) -> Result<Vec<SpliceInEvent>, SpliceInStoreError> {
    let _guard = kv.splice_in_lock.lock().await;
    let mut events = Vec::new();
    reconcile_signed_records_into(kv, activity, records, best_height, classify, &mut events)
        .await?;
    Ok(events)
}

/// A conflict counts only [`FINALIZATION_DEPTH`] blocks deep: a reorg can still undo a
/// shallower one, and the splice then confirms.
fn classify_signed_status(
    status: Option<&OnchainTxStatus>,
    best_height: u32,
    locked: bool,
) -> SignedOutcome {
    if locked {
        return SignedOutcome::Locked;
    }
    match status {
        Some(OnchainTxStatus::Conflicted { height, .. })
            if best_height.saturating_add(1).saturating_sub(*height) >= FINALIZATION_DEPTH =>
        {
            SignedOutcome::Conflicted
        }
        Some(
            OnchainTxStatus::Confirmed { .. }
            | OnchainTxStatus::Conflicted { .. }
            | OnchainTxStatus::Unconfirmed,
        )
        | None => SignedOutcome::Pending,
    }
}

fn classify_signed_on_node(
    node: &Node,
    lsp: PublicKey,
    txids: &[Txid],
) -> (u32, Vec<(Txid, SignedTxView)>) {
    let locked_txids: HashSet<Txid> = node
        .list_channels()
        .into_iter()
        .filter(|channel| channel.counterparty.node_id == lsp)
        .filter_map(|channel| channel.funding_txo.map(|txo| txo.txid))
        .collect();
    let onchain = node.onchain_payment();
    let best_height = onchain.best_block_height();
    let views = txids
        .iter()
        .map(|&txid| {
            let status = onchain.tx_status(&txid);
            let delta = onchain.tx_wallet_delta(&txid);
            let outcome =
                classify_signed_status(status.as_ref(), best_height, locked_txids.contains(&txid));
            (
                txid,
                SignedTxView {
                    delta,
                    outcome,
                    status,
                },
            )
        })
        .collect();
    (best_height, views)
}

fn signed_views_sync(node: &Node, records: &[SpliceInRecord], lsp: PublicKey) -> SignedViews {
    let txids: Vec<Txid> = records
        .iter()
        .filter_map(|record| match &record.state {
            SpliceInRecordState::Negotiating => None,
            SpliceInRecordState::Signed { candidates } => Some(candidates),
        })
        .flatten()
        .map(|candidate| candidate.txid)
        .collect();
    if txids.is_empty() {
        return SignedViews::default();
    }
    let (best_height, views) = classify_signed_on_node(node, lsp, &txids);
    SignedViews { best_height, views }
}

async fn reconcile_signed_with_views_into(
    kv: &KvStore,
    activity: &ActivityStore,
    read_views: impl FnOnce(&[SpliceInRecord]) -> SignedViews,
    out_events: &mut Vec<SpliceInEvent>,
) -> Result<(), SpliceInStoreError> {
    let _guard = kv.splice_in_lock.lock().await;
    let records = kv.list_splice_ins().await?.records;
    let live_ids: HashSet<UserSpliceId> = records.iter().map(|r| r.user_splice_id).collect();
    out_events.extend(
        kv.splice_in_ambiguous
            .take_absent_matching(&live_ids, |entry| {
                matches!(
                    entry.event,
                    SpliceInEvent::Confirmed { .. }
                        | SpliceInEvent::Failed {
                            reason: SpliceInFailure::Conflicted,
                        }
                )
            }),
    );
    if records.is_empty() {
        return Ok(());
    }
    let seen = read_views(&records);
    reconcile_signed_records_into(
        kv,
        activity,
        &records,
        seen.best_height,
        |txid| seen.of(txid),
        out_events,
    )
    .await
}

async fn reconcile_signed_into(
    node: &Node,
    kv: &KvStore,
    activity: &ActivityStore,
    lsp: PublicKey,
    out_events: &mut Vec<SpliceInEvent>,
) -> Result<(), SpliceInError> {
    // Brief sync mutex reads on `Node` (no `spawn_blocking`) keep `splice_in_lock` non-blocking.
    reconcile_signed_with_views_into(
        kv,
        activity,
        |records| signed_views_sync(node, records, lsp),
        out_events,
    )
    .await?;
    Ok(())
}

async fn reconcile_orphaned_negotiating_with(
    kv: &KvStore,
    activity: &ActivityStore,
    channels: &[ChannelDetails],
    is_splice_request_pending: impl Fn(UserSpliceId) -> bool,
) -> Result<Vec<SpliceInEvent>, SpliceInStoreError> {
    let _guard = kv.splice_in_lock.lock().await;
    let live_ids: HashSet<UserSpliceId> = channels
        .iter()
        .filter_map(|channel| channel.splice_details.as_ref())
        .flat_map(|details| details.candidates.iter())
        .filter_map(|candidate| candidate.contribution.as_ref())
        .filter_map(|contribution| contribution.user_splice_id)
        .collect();
    let records = kv.list_splice_ins().await?.records;
    let mut events = Vec::new();
    for record in records {
        if !matches!(record.state, SpliceInRecordState::Negotiating) {
            continue;
        }
        let id = record.user_splice_id;
        let pending_in_ldk = live_ids.contains(&id) || is_splice_request_pending(id);
        if !pending_in_ldk {
            let event = SpliceInEvent::Failed {
                reason: SpliceInFailure::Interrupted,
            };
            if record.contribution.is_some() {
                activity::record_splice_in_failed_with_ops(
                    activity,
                    id,
                    record.contribution,
                    None,
                    SpliceInActivityStatus::Failed,
                    activity::unix_now_secs(),
                    vec![kv::remove_splice_in_op(id)],
                    PreCommitActivityFailure::AbortBatch,
                )
                .await
                .map_err(|err| map_splice_batch_err(id, err))?;
            } else {
                kv.write_batch_kv(vec![kv::remove_splice_in_op(id)]).await?;
            }
            events.push(event);
        }
    }
    Ok(events)
}

/// Spec 03, Records and restarts: removes orphaned `Negotiating` records once queued events
/// have replayed and neither `splice_details` nor `ChannelManager` tracks them.
pub(crate) async fn reconcile_orphaned_negotiating(
    kv: &KvStore,
    activity: &ActivityStore,
    node: &Node,
    channels: &[ChannelDetails],
) -> Result<Vec<SpliceInEvent>, SpliceInStoreError> {
    reconcile_orphaned_negotiating_with(kv, activity, channels, |id| {
        node.splice_request_pending(id)
    })
    .await
}

/// Whether `event` can make a splice-in due.
pub(crate) fn runs_driver(event: &Event) -> bool {
    matches!(
        event,
        Event::ChannelReady { .. }
            | Event::OnchainWalletSynced { .. }
            | Event::PaymentReceived { .. }
            | Event::SpliceDiscarded { .. }
            | Event::SpliceNegotiationFailed { .. }
    )
}

/// Phase 1 durable splice-in event handling under `kv.splice_in_lock`, without running `drive`.
pub(crate) async fn handle_event_phase1(
    node: &Node,
    kv: &KvStore,
    activity: &ActivityStore,
    lsp: PublicKey,
    event: &Event,
    out_events: &mut Vec<SpliceInEvent>,
) -> Result<(), SpliceInError> {
    match event {
        Event::ChannelClosed { .. } | Event::OnchainWalletSynced { .. } => {
            reconcile_signed_into(node, kv, activity, lsp, out_events).await?;
        }
        Event::ChannelReady { funding_txo, .. } => {
            let _guard = kv.splice_in_lock.lock().await;
            let txid = funding_txo.map(|txo| txo.txid);
            on_channel_ready_locked(
                kv,
                activity,
                txid,
                |txid| {
                    let onchain = node.onchain_payment();
                    (
                        onchain.tx_status(&txid),
                        onchain.tx_wallet_delta(&txid),
                        onchain.best_block_height(),
                    )
                },
                out_events,
            )
            .await?;
        }
        Event::SpliceDiscarded {
            reason,
            txid,
            user_splice_id,
            ..
        } => {
            let _guard = kv.splice_in_lock.lock().await;
            on_splice_discarded_locked(
                kv,
                activity,
                *user_splice_id,
                *txid,
                *reason,
                |records| signed_views_sync(node, records, lsp),
                out_events,
            )
            .await?;
        }
        Event::SpliceNegotiated {
            new_funding_txo,
            user_splice_id,
            ..
        } => {
            let _guard = kv.splice_in_lock.lock().await;
            let txid = new_funding_txo.txid;
            on_splice_negotiated_locked(
                kv,
                activity,
                *user_splice_id,
                txid,
                |id| {
                    let channels = node.list_channels();
                    let onchain = node.onchain_payment();
                    NegotiatedNodeSnapshot {
                        best_height: onchain.best_block_height(),
                        contribution: find_contribution_in_channels(&channels, id, txid),
                        tx_delta: onchain.tx_wallet_delta(&txid),
                        tx_status: onchain.tx_status(&txid),
                    }
                },
                out_events,
            )
            .await?;
        }
        Event::SpliceNegotiationFailed {
            reason,
            user_splice_id,
            ..
        } => {
            let _guard = kv.splice_in_lock.lock().await;
            on_splice_negotiation_failed_locked(
                kv,
                activity,
                *user_splice_id,
                reason.as_ref(),
                out_events,
            )
            .await?;
        }
        _ => {}
    }
    Ok(())
}

/// Applies queued splice-in events during exclusive startup replay before `Node::start` (spec 04).
pub(crate) async fn replay_event(
    kv: &KvStore,
    activity: &ActivityStore,
    channels: &[ChannelDetails],
    event: &Event,
) -> Result<(), SpliceInStoreError> {
    match event {
        Event::ChannelReady { funding_txo, .. } => {
            let _ =
                on_channel_ready_with(kv, activity, funding_txo.map(|txo| txo.txid), None, None, 0)
                    .await?;
        }
        Event::SpliceDiscarded {
            reason,
            txid,
            user_splice_id,
            ..
        } => {
            // No chain view is passed, so a candidate left over is written as unconfirmed until
            // an on-chain sync reconciles it.
            let _ =
                on_splice_discarded_with(kv, activity, *user_splice_id, *txid, *reason, 0, |_| {
                    SignedTxView::unseen()
                })
                .await?;
        }
        Event::SpliceNegotiated {
            new_funding_txo,
            user_splice_id,
            ..
        } => {
            let _ = on_splice_negotiated_with(
                kv,
                activity,
                *user_splice_id,
                new_funding_txo.txid,
                None,
                None,
                0,
                |id| find_contribution_in_channels(channels, id, new_funding_txo.txid),
            )
            .await?;
        }
        Event::SpliceNegotiationFailed {
            reason,
            user_splice_id,
            ..
        } => {
            let _ =
                on_splice_negotiation_failed_with(kv, activity, *user_splice_id, reason.as_ref())
                    .await?;
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use crate::activity::{ActivitySource, handle_node_event_with};
    use crate::kv::{ACTIVITY_SECONDARY, signed};
    use std::cell::RefCell;
    use std::time::Duration;

    use tender_core::activity::{ActivityId, ActivityKind};
    use tender_core::amount::Msat;
    use tender_core::fee_rate::SatPerVb;
    use tender_core::invoice::deadline;
    use tender_ldk_engine::bitcoin::BlockHash;
    use tender_ldk_engine::bitcoin::hashes::Hash as _;
    use tender_ldk_engine::config::ChannelConfig;
    use tender_ldk_engine::lightning::io;
    use tender_ldk_engine::lightning::ln::channel_state::ChannelShutdownState;
    use tender_ldk_engine::lightning::ln::channelmanager::PaymentId;
    use tender_ldk_engine::lightning::ln::types::ChannelId;
    use tender_ldk_engine::lightning::util::persist::PaginatedKVStoreSyncWrapper;
    use tender_ldk_engine::lightning_types::features::{ChannelTypeFeatures, InitFeatures};
    use tender_ldk_engine::lightning_types::payment::PaymentHash;
    use tender_ldk_engine::lightning_types::string::UntrustedString;
    use tender_ldk_engine::payment::PaymentRecord;
    use tender_ldk_engine::{
        BalanceDetails, ChannelCounterparty, ConfirmedSpliceCandidate, SpliceDetails,
    };

    use super::*;
    use crate::kv::Capacity;

    const LSP: &str = "02eec7245d6b7d2ccb30380bfbe2a3648cd7a942653f5aa340edcea1f283686619";

    const NOW: Duration = Duration::from_secs(1_700_000_000);

    fn lsp() -> PublicKey {
        LSP.parse().unwrap()
    }

    fn config() -> SpliceInConfig {
        SpliceInConfig {
            lsp: lsp(),
            max_splice_in_fee_rate: MaxSpliceInFeeRate::default(),
            max_splice_in_fee_share: MaxSpliceInFeeShare::default(),
        }
    }

    pub(crate) fn usable_channel() -> ChannelDetails {
        ChannelDetails {
            channel_id: ChannelId([1; 32]),
            counterparty: ChannelCounterparty {
                node_id: lsp(),
                features: InitFeatures::empty(),
                unspendable_punishment_reserve: 0,
                forwarding_info: None,
                outbound_htlc_minimum_msat: None,
                outbound_htlc_maximum_msat: None,
            },
            funding_txo: Some(OutPoint::new(Txid::from_byte_array([2; 32]), 0)),
            funding_redeem_script: None,
            short_channel_id: None,
            outbound_scid_alias: None,
            inbound_scid_alias: None,
            channel_value_sats: 50_000,
            unspendable_punishment_reserve: None,
            user_channel_id: UserChannelId(42),
            feerate_sat_per_1000_weight: 0,
            outbound_capacity_msat: 49_500_000,
            inbound_capacity_msat: 500_000,
            confirmations_required: Some(0),
            confirmations: Some(1),
            is_outbound: false,
            is_channel_ready: true,
            is_usable: true,
            is_announced: false,
            cltv_expiry_delta: None,
            next_outbound_htlc_limit_msat: 50_000_000,
            next_outbound_htlc_minimum_msat: 1,
            next_splice_out_maximum_sat: 48_000,
            force_close_spend_delay: None,
            inbound_htlc_minimum_msat: 1,
            inbound_htlc_maximum_msat: None,
            config: ChannelConfig::default(),
            channel_shutdown_state: Some(ChannelShutdownState::NotShuttingDown),
            reserve_type: None,
            channel_type: Some(ChannelTypeFeatures::anchors_zero_fee_commitments()),
            pending_inbound_htlcs: Vec::new(),
            pending_outbound_htlcs: Vec::new(),
            current_dust_exposure_msat: None,
            splice_details: None,
        }
    }

    fn confirmed_utxo(vout: u32, value_sats: u64, is_locked: bool) -> UnspentOutput {
        UnspentOutput {
            outpoint: OutPoint::new(Txid::from_byte_array([9; 32]), vout),
            value_sats,
            confirmation_status: ConfirmationStatus::Confirmed {
                block_hash: BlockHash::from_byte_array([3; 32]),
                height: 100,
                timestamp: 1_700_000_000,
            },
            is_locked,
            is_internal: false,
        }
    }

    fn unconfirmed_utxo(vout: u32, value_sats: u64) -> UnspentOutput {
        UnspentOutput {
            outpoint: OutPoint::new(Txid::from_byte_array([8; 32]), vout),
            value_sats,
            confirmation_status: ConfirmationStatus::Unconfirmed,
            is_locked: false,
            is_internal: false,
        }
    }

    fn block_on<F: Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(future)
    }

    #[test]
    fn splice_in_failure_codes_are_snake_case_and_cover_every_reason() {
        assert_eq!(SpliceInFailure::Abandoned.code(), "abandoned");
        assert_eq!(SpliceInFailure::Conflicted.code(), "conflicted");
        assert_eq!(
            SpliceInFailure::ContributionMismatch.code(),
            "contribution_mismatch"
        );
        assert_eq!(SpliceInFailure::Interrupted.code(), "interrupted");
        assert_eq!(SpliceInFailure::Superseded.code(), "superseded");
        for (ldk, expected) in [
            (None, SpliceInFailure::Unknown),
            (Some(SpliceFailureReason::Unknown), SpliceInFailure::Unknown),
            (
                Some(SpliceFailureReason::PeerDisconnected),
                SpliceInFailure::PeerDisconnected,
            ),
            (
                Some(SpliceFailureReason::CounterpartyAborted {
                    msg: UntrustedString("abort".to_string()),
                }),
                SpliceInFailure::CounterpartyAborted,
            ),
            (
                Some(SpliceFailureReason::NegotiationError {
                    msg: "err".to_string(),
                }),
                SpliceInFailure::NegotiationError,
            ),
            (
                Some(SpliceFailureReason::ContributionInvalid),
                SpliceInFailure::ContributionInvalid,
            ),
            (
                Some(SpliceFailureReason::LocallyCanceled),
                SpliceInFailure::LocallyCanceled,
            ),
            (
                Some(SpliceFailureReason::ChannelClosing),
                SpliceInFailure::ChannelClosing,
            ),
            (
                Some(SpliceFailureReason::FeeRateTooLow),
                SpliceInFailure::FeeRateTooLow,
            ),
            (
                Some(SpliceFailureReason::CannotInitiateRbf),
                SpliceInFailure::CannotInitiateRbf,
            ),
        ] {
            let mapped = SpliceInFailure::from(ldk.as_ref());
            assert_eq!(mapped, expected);
            assert!(
                mapped
                    .code()
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
            );
        }
        assert_eq!(
            SpliceInFailure::from(SpliceDiscardReason::Abandoned),
            SpliceInFailure::Abandoned
        );
        assert_eq!(
            SpliceInFailure::from(SpliceDiscardReason::ChannelClosed),
            SpliceInFailure::Conflicted
        );
        assert_eq!(
            SpliceInFailure::from(SpliceDiscardReason::Conflicted),
            SpliceInFailure::Conflicted
        );
        assert_eq!(
            SpliceInFailure::from(SpliceDiscardReason::Superseded),
            SpliceInFailure::Superseded
        );
    }

    #[test]
    fn next_user_splice_id_uses_os_rng_and_produces_non_zero_distinct_ids() {
        let first = next_user_splice_id().unwrap();
        let second = next_user_splice_id().unwrap();
        assert_ne!(first.0, 0);
        assert_ne!(second.0, 0);
        assert_ne!(first, second);
    }

    #[test]
    fn driver_passes_exact_included_coins_to_splice_in_with_inputs_and_records_contribution() {
        let kv = KvStore::in_memory();
        let id = UserSpliceId(77);
        let small = confirmed_utxo(0, 136, false);
        let large = confirmed_utxo(1, 50_000, false);
        let locked = confirmed_utxo(2, 20_000, true);
        let unconfirmed = unconfirmed_utxo(3, 30_000);
        let rate = FeeRate::from_sat_per_kwu(500);
        let snapshot = NodeSnapshot {
            tip: 100,
            now: NOW,
            channels: vec![usable_channel()],
            has_negotiating_send: false,
            has_open_bump_claims: false,
            unspent: vec![small, large.clone(), locked, unconfirmed],
            funding_fee_rate: rate,
        };
        let seen_pre_record = Arc::new(std::sync::Mutex::new(None));
        let seen_call = RefCell::new(None);

        block_on(async {
            let event = drive_with(
                &kv,
                config(),
                snapshot,
                &mut LastHold::default(),
                || Ok(id),
                |target, call_rate, outpoints, expected, call_id| {
                    let kv = kv.clone();
                    let seen_pre_record = Arc::clone(&seen_pre_record);
                    *seen_call.borrow_mut() =
                        Some((target, call_rate, outpoints, expected, call_id));
                    async move {
                        let pre = kv.read_splice_in(call_id).await.unwrap();
                        *seen_pre_record.lock().unwrap() = pre;
                        Ok(Ok(SpliceContribution {
                            parameters: SpliceParameters::In {
                                amount_sats: 49_566,
                            },
                            estimated_fee_sats: 434,
                            feerate_sat_per_kwu: 500,
                            user_splice_id: Some(call_id),
                        }))
                    }
                },
            )
            .await
            .unwrap();

            assert_eq!(event, None);
            assert_eq!(
                *seen_pre_record.lock().unwrap(),
                Some(SpliceInRecord {
                    user_splice_id: id,
                    rate,
                    contribution: None,
                    state: SpliceInRecordState::Negotiating,
                })
            );
            assert_eq!(
                *seen_call.borrow(),
                Some((
                    ChannelTarget {
                        user_channel_id: UserChannelId(42),
                        counterparty_node_id: lsp(),
                    },
                    rate,
                    vec![large.outpoint],
                    ExpectedSpliceInContribution {
                        total_input_sats: 50_000,
                        max_fee_sats: 435,
                    },
                    id,
                ))
            );
            assert_eq!(
                kv.read_splice_in(id).await.unwrap(),
                Some(SpliceInRecord {
                    user_splice_id: id,
                    rate,
                    contribution: Some(RecordedContribution {
                        added: Sat(49_566),
                        fee: Sat(434),
                    }),
                    state: SpliceInRecordState::Negotiating,
                })
            );
        });
    }

    fn held_snapshot(
        channels: Vec<ChannelDetails>,
        unspent: Vec<UnspentOutput>,
        kwu: u64,
    ) -> NodeSnapshot {
        NodeSnapshot {
            tip: 100,
            now: NOW,
            channels,
            has_negotiating_send: false,
            has_open_bump_claims: false,
            unspent,
            funding_fee_rate: FeeRate::from_sat_per_kwu(kwu),
        }
    }

    async fn drive_held(
        kv: &KvStore,
        config: SpliceInConfig,
        snapshot: NodeSnapshot,
        last_hold: &mut LastHold<OutPoint>,
    ) -> Option<SpliceInEvent> {
        drive_with(
            kv,
            config,
            snapshot,
            last_hold,
            || Ok(UserSpliceId(300)),
            |_, _, _, _, _| async { panic!("held coins must not call splice_in_with_inputs") },
        )
        .await
        .unwrap()
    }

    fn over_share(amount: u64, fee: u64) -> SpliceInEvent {
        SpliceInEvent::Held {
            part: HeldPart::FeeOverShare {
                amount: Msat(amount),
                fee: Msat(fee),
                max_share: MaxSpliceInFeeShare::default(),
            },
        }
    }

    #[test]
    fn driver_raises_splice_in_held_once_while_the_same_coins_stay_over_the_fee_share() {
        let kv = KvStore::in_memory();
        let mut last_hold = LastHold::default();
        let one = || vec![confirmed_utxo(0, 600, false)];

        block_on(async {
            let snapshot = held_snapshot(vec![usable_channel()], one(), 253);
            assert_eq!(
                drive_held(&kv, config(), snapshot, &mut last_hold).await,
                Some(over_share(600_000, 221_000))
            );
            let snapshot = held_snapshot(vec![usable_channel()], one(), 253);
            assert_eq!(
                drive_held(&kv, config(), snapshot, &mut last_hold).await,
                None
            );
            let two = vec![confirmed_utxo(0, 600, false), confirmed_utxo(1, 100, false)];
            let snapshot = held_snapshot(vec![usable_channel()], two, 253);
            assert_eq!(
                drive_held(&kv, config(), snapshot, &mut last_hold).await,
                Some(over_share(700_000, 289_000))
            );
            assert_eq!(kv.list_splice_ins().await.unwrap().records, Vec::new());
        });
    }

    /// Spec 03, Events: LDK Node applies a sync to the wallet before it queues the sync's event,
    /// so a decision on an event queued earlier reads the outputs that sync reports.
    #[test]
    fn a_hold_an_earlier_event_raises_comes_before_its_deposits_onchain_received() {
        use std::collections::HashMap;

        use tender_ldk_engine::OnchainSyncedTx;
        use tender_ldk_engine::payment::PaymentDirection;

        use crate::wait::{DepositConfirmation, detect_onchain_received_for_test};

        let kv = KvStore::in_memory();
        let mut last_hold = LastHold::default();
        let deposit = || vec![confirmed_utxo(0, 600, false)];
        let txid = Txid::from_byte_array([9; 32]);
        let mut seen = HashMap::from([(txid, DepositConfirmation::Unconfirmed)]);

        block_on(async {
            let snapshot = held_snapshot(vec![usable_channel()], deposit(), 253);
            assert_eq!(
                drive_held(&kv, config(), snapshot, &mut last_hold).await,
                Some(over_share(600_000, 221_000))
            );
            assert_eq!(
                detect_onchain_received_for_test(&mut seen, &[], &deposit()),
                vec![]
            );

            let synced = OnchainSyncedTx {
                txid,
                direction: PaymentDirection::Inbound,
                tx_type: None,
                payment_id: None,
            };
            assert_eq!(
                detect_onchain_received_for_test(&mut seen, &[synced], &deposit()),
                vec![(txid, DepositConfirmation::Confirmed)]
            );
            let snapshot = held_snapshot(vec![usable_channel()], deposit(), 253);
            assert_eq!(
                drive_held(&kv, config(), snapshot, &mut last_hold).await,
                None
            );
        });
    }

    #[test]
    fn driver_raises_splice_in_held_over_the_limit_with_the_estimate_and_the_limit() {
        let kv = KvStore::in_memory();
        let mut last_hold = LastHold::default();
        let limit = MaxSpliceInFeeRate(SatPerVb::new(4).unwrap());
        let config = SpliceInConfig {
            max_splice_in_fee_rate: limit,
            ..config()
        };
        let unspent = || vec![confirmed_utxo(0, 50_000, false)];

        block_on(async {
            let snapshot = held_snapshot(vec![usable_channel()], unspent(), 1_250);
            assert_eq!(
                drive_held(&kv, config, snapshot, &mut last_hold).await,
                Some(SpliceInEvent::Held {
                    part: HeldPart::FeeOverLimit {
                        amount: Msat(50_000_000),
                        estimate: SatPerVb::new(5).unwrap(),
                        limit,
                    },
                })
            );
            let snapshot = held_snapshot(vec![usable_channel()], unspent(), 1_500);
            assert_eq!(
                drive_held(&kv, config, snapshot, &mut last_hold).await,
                None
            );
            assert_eq!(kv.list_splice_ins().await.unwrap().records, Vec::new());
        });
    }

    #[test]
    fn driver_raises_splice_in_held_again_when_the_same_coins_are_held_after_no_channel() {
        let kv = KvStore::in_memory();
        let mut last_hold = LastHold::default();
        let one = || vec![confirmed_utxo(0, 600, false)];

        block_on(async {
            let snapshot = held_snapshot(vec![usable_channel()], one(), 253);
            assert_eq!(
                drive_held(&kv, config(), snapshot, &mut last_hold).await,
                Some(over_share(600_000, 221_000))
            );
            let snapshot = held_snapshot(Vec::new(), one(), 253);
            assert_eq!(
                drive_held(&kv, config(), snapshot, &mut last_hold).await,
                None
            );
            let snapshot = held_snapshot(vec![usable_channel()], one(), 253);
            assert_eq!(
                drive_held(&kv, config(), snapshot, &mut last_hold).await,
                Some(over_share(600_000, 221_000))
            );
        });
    }

    #[test]
    fn driver_raises_splice_in_held_again_once_a_failed_splice_frees_the_same_coins() {
        let kv = KvStore::in_memory();
        let mut last_hold = LastHold::default();
        let limit = MaxSpliceInFeeRate(SatPerVb::new(4).unwrap());
        let config = SpliceInConfig {
            max_splice_in_fee_rate: limit,
            ..config()
        };
        let id = UserSpliceId(400);
        let unspent = || vec![confirmed_utxo(0, 50_000, false)];
        let over_limit = SpliceInEvent::Held {
            part: HeldPart::FeeOverLimit {
                amount: Msat(50_000_000),
                estimate: SatPerVb::new(5).unwrap(),
                limit,
            },
        };

        block_on(async {
            let snapshot = held_snapshot(vec![usable_channel()], unspent(), 1_250);
            assert_eq!(
                drive_held(&kv, config, snapshot, &mut last_hold).await,
                Some(over_limit)
            );

            let snapshot = held_snapshot(vec![usable_channel()], unspent(), 1_000);
            let started = drive_with(
                &kv,
                config,
                snapshot,
                &mut last_hold,
                || Ok(id),
                |_, _, _, _, call_id| async move {
                    Ok(Ok(SpliceContribution {
                        parameters: SpliceParameters::In {
                            amount_sats: 49_130,
                        },
                        estimated_fee_sats: 870,
                        feerate_sat_per_kwu: 1_000,
                        user_splice_id: Some(call_id),
                    }))
                },
            )
            .await
            .unwrap();
            assert_eq!(started, None);
            assert!(kv.read_splice_in(id).await.unwrap().is_some());

            let snapshot = held_snapshot(vec![usable_channel()], unspent(), 1_250);
            let (store, hold) = (&kv, &mut last_hold);
            let activity = ActivityStore::new(kv.clone());
            let mut events: Vec<SpliceInEvent> = on_splice_negotiation_failed_with(
                &kv,
                &activity,
                Some(id),
                Some(&SpliceFailureReason::PeerDisconnected),
            )
            .await
            .unwrap()
            .into_iter()
            .collect();
            events.extend(drive_held(store, config, snapshot, hold).await);
            assert_eq!(
                events,
                [
                    SpliceInEvent::Failed {
                        reason: SpliceInFailure::PeerDisconnected,
                    },
                    over_limit,
                ]
            );
            assert_eq!(kv.read_splice_in(id).await.unwrap(), None);
        });
    }

    #[test]
    fn driver_refuses_contribution_mismatch_removes_record_and_emits_failed_without_stopping_loop()
    {
        let kv = KvStore::in_memory();
        let rate = FeeRate::from_sat_per_kwu(500);
        let id = UserSpliceId(79);
        let snapshot = NodeSnapshot {
            tip: 100,
            now: NOW,
            channels: vec![usable_channel()],
            has_negotiating_send: false,
            has_open_bump_claims: false,
            unspent: vec![confirmed_utxo(1, 50_000, false)],
            funding_fee_rate: rate,
        };
        let calls = RefCell::new(0_usize);
        let seen_expected = RefCell::new(None);

        block_on(async {
            let event = drive_with(
                &kv,
                config(),
                snapshot,
                &mut LastHold::default(),
                || Ok(id),
                |_, _, _, expected, _| {
                    *calls.borrow_mut() += 1;
                    *seen_expected.borrow_mut() = Some(expected);
                    async { Ok(Err(NodeError::SpliceContributionMismatch)) }
                },
            )
            .await
            .unwrap();

            assert_eq!(*calls.borrow(), 1);
            assert_eq!(
                *seen_expected.borrow(),
                Some(ExpectedSpliceInContribution {
                    total_input_sats: 50_000,
                    max_fee_sats: 435,
                })
            );
            assert_eq!(
                event,
                Some(SpliceInEvent::Failed {
                    reason: SpliceInFailure::ContributionMismatch,
                })
            );
            assert_eq!(kv.read_splice_in(id).await.unwrap(), None);
        });
    }

    #[test]
    fn driver_refuses_duplicate_user_splice_id_without_overwriting_existing_record() {
        let kv = KvStore::in_memory();
        let existing_id = UserSpliceId(81);
        let existing = SpliceInRecord {
            user_splice_id: existing_id,
            rate: FeeRate::from_sat_per_kwu(253),
            contribution: Some(RecordedContribution {
                added: Sat(9_779),
                fee: Sat(221),
            }),
            state: signed(Txid::from_byte_array([0x11; 32])),
        };
        let snapshot = NodeSnapshot {
            tip: 100,
            now: NOW,
            channels: vec![usable_channel()],
            has_negotiating_send: false,
            has_open_bump_claims: false,
            unspent: vec![confirmed_utxo(1, 50_000, false)],
            funding_fee_rate: FeeRate::from_sat_per_kwu(500),
        };

        block_on(async {
            kv.write_splice_in(&existing).await.unwrap();
            let err = drive_with(
                &kv,
                config(),
                snapshot,
                &mut LastHold::default(),
                || Ok(existing_id),
                |_, _, _, _, _| async { panic!("duplicate id must not call LDK") },
            )
            .await
            .unwrap_err();
            assert!(matches!(
                err,
                SpliceInError::DuplicateSpliceId { user_splice_id } if user_splice_id == existing_id
            ));
            assert_eq!(
                kv.read_splice_in(existing_id).await.unwrap(),
                Some(existing)
            );
        });
    }

    #[test]
    fn driver_removes_pre_ldk_record_when_splice_in_with_inputs_fails() {
        let kv = KvStore::in_memory();
        let id = UserSpliceId(88);
        let snapshot = NodeSnapshot {
            tip: 100,
            now: NOW,
            channels: vec![usable_channel()],
            has_negotiating_send: false,
            has_open_bump_claims: false,
            unspent: vec![confirmed_utxo(0, 50_000, false)],
            funding_fee_rate: FeeRate::from_sat_per_kwu(500),
        };

        block_on(async {
            let event = drive_with(
                &kv,
                config(),
                snapshot,
                &mut LastHold::default(),
                || Ok(id),
                |_, _, _, _, _| async { Ok(Err(NodeError::ChannelSplicingFailed)) },
            )
            .await
            .unwrap();
            assert_eq!(event, None);
            assert_eq!(kv.read_splice_in(id).await.unwrap(), None);
        });
    }

    #[test]
    fn startup_repair_fails_orphaned_negotiating_record_and_unblocks_later_splice_ins() {
        let kv = KvStore::in_memory();
        let orphan_id = UserSpliceId(201);
        let live_id = UserSpliceId(202);
        let signed_id = UserSpliceId(203);
        let rate = FeeRate::from_sat_per_kwu(500);
        let orphan = SpliceInRecord {
            user_splice_id: orphan_id,
            rate,
            contribution: None,
            state: SpliceInRecordState::Negotiating,
        };
        let live = SpliceInRecord {
            user_splice_id: live_id,
            rate,
            contribution: None,
            state: SpliceInRecordState::Negotiating,
        };
        let signed = SpliceInRecord {
            user_splice_id: signed_id,
            rate,
            contribution: Some(RecordedContribution {
                added: Sat(49_565),
                fee: Sat(435),
            }),
            state: signed(Txid::from_byte_array([0xab; 32])),
        };
        let channel_with_live = ChannelDetails {
            splice_details: Some(SpliceDetails {
                candidates: vec![SpliceCandidate {
                    contribution: Some(SpliceContribution {
                        parameters: SpliceParameters::In {
                            amount_sats: 10_000,
                        },
                        estimated_fee_sats: 435,
                        feerate_sat_per_kwu: 500,
                        user_splice_id: Some(live_id),
                    }),
                    status: SpliceCandidateStatus::WaitingOnQuiescence,
                }],
                confirmed_candidate: None,
                received_splice_locked_txid: None,
            }),
            ..usable_channel()
        };

        block_on(async {
            kv.write_splice_in(&orphan).await.unwrap();
            let before = kv.list_splice_ins().await.unwrap().records;
            assert_eq!(
                channel_state(lsp(), &[usable_channel()], &before, false, false),
                (CoreChannel::Busy, None)
            );

            kv.write_splice_in(&live).await.unwrap();
            kv.write_splice_in(&signed).await.unwrap();
            let events = reconcile_orphaned_negotiating_with(
                &kv,
                &ActivityStore::new(kv.clone()),
                &[channel_with_live],
                |_| false,
            )
            .await
            .unwrap();
            assert_eq!(
                events,
                vec![SpliceInEvent::Failed {
                    reason: SpliceInFailure::Interrupted,
                }]
            );
            assert_eq!(kv.read_splice_in(orphan_id).await.unwrap(), None);
            assert_eq!(kv.read_splice_in(live_id).await.unwrap(), Some(live));
            assert_eq!(kv.read_splice_in(signed_id).await.unwrap(), Some(signed));

            kv.remove_splice_in(live_id).await.unwrap();
            let after = kv.list_splice_ins().await.unwrap().records;
            assert!(matches!(
                channel_state(lsp(), &[usable_channel()], &after, false, false),
                (CoreChannel::Ready, Some(_))
            ));
        });
    }

    #[test]
    fn startup_repair_keeps_negotiating_record_when_ldk_reports_splice_request_pending() {
        let kv = KvStore::in_memory();
        let locked_before_crash_id = UserSpliceId(210);
        let orphan_id = UserSpliceId(211);
        let rate = FeeRate::from_sat_per_kwu(500);
        let locked_before_crash = SpliceInRecord {
            user_splice_id: locked_before_crash_id,
            rate,
            contribution: None,
            state: SpliceInRecordState::Negotiating,
        };
        let orphan = SpliceInRecord {
            user_splice_id: orphan_id,
            rate,
            contribution: None,
            state: SpliceInRecordState::Negotiating,
        };
        block_on(async {
            kv.write_splice_in(&locked_before_crash).await.unwrap();
            kv.write_splice_in(&orphan).await.unwrap();

            let events = reconcile_orphaned_negotiating_with(
                &kv,
                &ActivityStore::new(kv.clone()),
                &[usable_channel()],
                |id| id == locked_before_crash_id,
            )
            .await
            .unwrap();

            assert_eq!(
                events,
                vec![SpliceInEvent::Failed {
                    reason: SpliceInFailure::Interrupted,
                }]
            );
            assert_eq!(
                kv.read_splice_in(locked_before_crash_id).await.unwrap(),
                Some(locked_before_crash)
            );
            assert_eq!(kv.read_splice_in(orphan_id).await.unwrap(), None);
        });
    }

    #[test]
    fn startup_repair_leaves_a_closed_channels_splice_in_to_its_queued_failure() {
        let kv = KvStore::in_memory();
        let id = UserSpliceId(212);
        let record = SpliceInRecord {
            user_splice_id: id,
            rate: FeeRate::from_sat_per_kwu(500),
            contribution: None,
            state: SpliceInRecordState::Negotiating,
        };

        block_on(async {
            kv.write_splice_in(&record).await.unwrap();

            let at_start = reconcile_orphaned_negotiating_with(
                &kv,
                &ActivityStore::new(kv.clone()),
                &[],
                |asked| asked == id,
            )
            .await
            .unwrap();
            assert_eq!(at_start, Vec::new());
            assert_eq!(kv.read_splice_in(id).await.unwrap(), Some(record));

            let delivered = on_splice_negotiation_failed_with(
                &kv,
                &ActivityStore::new(kv.clone()),
                Some(id),
                Some(&SpliceFailureReason::ChannelClosing),
            )
            .await
            .unwrap();
            assert_eq!(
                delivered,
                Some(SpliceInEvent::Failed {
                    reason: SpliceInFailure::ChannelClosing,
                })
            );
            assert_eq!(kv.read_splice_in(id).await.unwrap(), None);
        });
    }

    pub(crate) fn splice(candidates: Vec<SpliceCandidate>) -> SpliceDetails {
        SpliceDetails {
            candidates,
            confirmed_candidate: None,
            received_splice_locked_txid: None,
        }
    }

    pub(crate) fn ours(status: SpliceCandidateStatus) -> SpliceCandidate {
        SpliceCandidate {
            contribution: Some(SpliceContribution {
                parameters: SpliceParameters::In {
                    amount_sats: 10_000,
                },
                estimated_fee_sats: 435,
                feerate_sat_per_kwu: 500,
                user_splice_id: Some(UserSpliceId(1)),
            }),
            status,
        }
    }

    fn txid(byte: u8) -> Txid {
        Txid::from_byte_array([byte; 32])
    }

    fn negotiated(byte: u8) -> SpliceCandidateStatus {
        SpliceCandidateStatus::Negotiated {
            txid: txid(byte),
            new_channel_value_satoshis: 60_000,
        }
    }

    fn unlocked(details: SpliceDetails) -> Option<UnlockedSplice<Txid>> {
        unlocked_splice(&ChannelDetails {
            splice_details: Some(details),
            ..usable_channel()
        })
    }

    #[test]
    fn our_splice_is_unlocked_in_every_status_and_named_once_signed() {
        let signed = |byte, confirmations| {
            Some(UnlockedSplice::Signed(SignedSplice {
                txid: txid(byte),
                confirmations,
            }))
        };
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
                new_channel_value_satoshis: 60_000,
            },
            SpliceCandidateStatus::AwaitingSignatures {
                is_initiator: true,
                funding_feerate_sat_per_1000_weight: 500,
                new_channel_value_satoshis: 60_000,
                txid: txid(9),
            },
        ] {
            let alone = unlocked(splice(vec![ours(status.clone())]));
            assert_eq!(alone, Some(UnlockedSplice::Negotiating), "{status:?}");
            let bumping = unlocked(splice(vec![ours(negotiated(1)), ours(status.clone())]));
            assert_eq!(bumping, signed(1, 0), "{status:?}");
        }
        let rounds = || vec![ours(negotiated(1)), ours(negotiated(2))];
        assert_eq!(unlocked(splice(rounds())), signed(2, 0));
        let confirmed = SpliceDetails {
            confirmed_candidate: Some(ConfirmedSpliceCandidate {
                txid: txid(1),
                confirmations: 3,
                confirmations_required: 6,
                splice_locked_sent: false,
            }),
            ..splice(rounds())
        };
        assert_eq!(unlocked(confirmed), signed(1, 3));
    }

    #[test]
    fn a_splice_only_the_lsp_funds_refuses_nothing() {
        let lsps = SpliceCandidate {
            contribution: None,
            status: negotiated(1),
        };
        assert_eq!(unlocked(splice(vec![lsps])), None);
        assert_eq!(unlocked(splice(Vec::new())), None);
        assert_eq!(unlocked_splice(&usable_channel()), None);
    }

    fn due_snapshot() -> NodeSnapshot {
        held_snapshot(
            vec![usable_channel()],
            vec![confirmed_utxo(0, 50_000, false)],
            500,
        )
    }

    #[test]
    fn a_splice_in_due_while_a_receive_is_buying_is_queued_with_no_record() {
        let kv = KvStore::in_memory();
        let slot = SpliceSlot::default();
        let mut driver = Driver::new(config(), slot.clone());
        block_on(async {
            let buying = slot.buy().await;
            let due = due_with(&kv, &due_snapshot(), &mut driver).await.unwrap();
            assert!(matches!(due, (None, None)));
            assert_eq!(kv.list_splice_ins().await.unwrap().records, Vec::new());
            drop(buying);
            let queued = tokio::time::timeout(Duration::from_secs(5), driver.queued()).await;
            drop(queued.expect("the start was queued"));
            let due = due_with(&kv, &due_snapshot(), &mut driver).await.unwrap();
            assert!(matches!(due, (Some(_), None)));
        });
    }

    /// Whether the driver, with the slot, starts a splice-in of `due_snapshot`'s coin once the
    /// chain is at `tip`.
    async fn starts_at(kv: &KvStore, tip: u32) -> bool {
        let snapshot = NodeSnapshot {
            tip,
            ..due_snapshot()
        };
        let called = std::cell::Cell::new(false);
        let event = drive_with(
            kv,
            config(),
            snapshot,
            &mut LastHold::default(),
            || Ok(UserSpliceId(1)),
            |_, _, _, _, _| {
                called.set(true);
                async { Ok(Err(NodeError::ChannelSplicingFailed)) }
            },
        )
        .await
        .unwrap();
        assert_eq!(event, None);
        assert_eq!(kv.list_splice_ins().await.unwrap().records, Vec::new());
        called.get()
    }

    #[test]
    fn a_splice_in_waits_for_a_bought_invoice_until_its_coin_has_6_confirmations() {
        let kv = KvStore::in_memory();
        let hash = PaymentHash([5; 32]);
        let ends = deadline(NOW + Duration::from_secs(1)).unwrap();
        block_on(async {
            kv.write_open_invoice(hash, ends, Capacity::Existing)
                .await
                .unwrap();
            assert!(starts_at(&kv, 100).await);
            kv.write_open_invoice(hash, ends, Capacity::Bought)
                .await
                .unwrap();
            assert!(!starts_at(&kv, 100).await);
            assert!(!starts_at(&kv, 104).await);
            assert!(starts_at(&kv, 105).await);
            // LDK's tip trails the block that confirmed the coin.
            assert!(!starts_at(&kv, 99).await);
            let expired = deadline(NOW.saturating_sub(Duration::from_secs(1))).unwrap();
            kv.write_open_invoice(hash, expired, Capacity::Bought)
                .await
                .unwrap();
            assert!(starts_at(&kv, 100).await);
            kv.write_open_invoice(hash, ends, Capacity::Bought)
                .await
                .unwrap();
            assert!(!starts_at(&kv, 100).await);
            kv.remove_open_invoice(hash).await.unwrap();
            assert!(starts_at(&kv, 100).await);
        });
    }

    #[test]
    fn a_start_queued_behind_a_buy_waits_for_the_invoice_it_bought() {
        let kv = KvStore::in_memory();
        let slot = SpliceSlot::default();
        let mut driver = Driver::new(config(), slot.clone());
        block_on(async {
            let buying = slot.buy().await;
            let due = due_with(&kv, &due_snapshot(), &mut driver).await.unwrap();
            assert!(matches!(due, (None, None)));
            let ends = deadline(NOW + Duration::from_hours(1)).unwrap();
            kv.write_open_invoice(PaymentHash([5; 32]), ends, Capacity::Bought)
                .await
                .unwrap();
            drop(buying);
            let queued = tokio::time::timeout(Duration::from_secs(5), driver.queued()).await;
            let _starting = queued.expect("the start was queued");
            assert!(!starts_at(&kv, 100).await);
        });
    }

    #[test]
    fn a_deposit_held_by_a_bought_invoice_queues_no_start_behind_a_buy() {
        let kv = KvStore::in_memory();
        let slot = SpliceSlot::default();
        let mut driver = Driver::new(config(), slot.clone());
        block_on(async {
            let ends = deadline(NOW + Duration::from_hours(1)).unwrap();
            kv.write_open_invoice(PaymentHash([5; 32]), ends, Capacity::Bought)
                .await
                .unwrap();
            let buying = slot.buy().await;
            let due = due_with(&kv, &due_snapshot(), &mut driver).await.unwrap();
            assert!(matches!(due, (None, None)));
            drop(buying);
            let queued = tokio::time::timeout(Duration::from_millis(1), driver.queued()).await;
            assert!(queued.is_err(), "a hold queued a start");
        });
    }

    #[test]
    fn a_held_deposit_takes_no_slot_and_is_reported_though_a_receive_is_buying() {
        let kv = KvStore::in_memory();
        let slot = SpliceSlot::default();
        let mut driver = Driver::new(config(), slot.clone());
        let held = held_snapshot(
            vec![usable_channel()],
            vec![confirmed_utxo(0, 600, false)],
            253,
        );
        block_on(async {
            let buying = slot.buy().await;
            let (starting, event) = due_with(&kv, &held, &mut driver).await.unwrap();
            assert!(starting.is_none());
            assert_eq!(event, Some(over_share(600_000, 221_000)));
            drop(buying);
            let queued = tokio::time::timeout(Duration::from_millis(1), driver.queued()).await;
            assert!(queued.is_err(), "a hold queued a start");
        });
    }

    #[test]
    fn lsp_only_splice_does_not_mark_channel_busy_while_wallet_splice_does() {
        let lsp_only = ChannelDetails {
            splice_details: Some(SpliceDetails {
                candidates: vec![SpliceCandidate {
                    contribution: None,
                    status: SpliceCandidateStatus::WaitingOnQuiescence,
                }],
                confirmed_candidate: None,
                received_splice_locked_txid: None,
            }),
            ..usable_channel()
        };
        assert!(matches!(
            channel_state(lsp(), &[lsp_only], &[], false, false),
            (CoreChannel::Ready, Some(_))
        ));

        let wallet_splice = ChannelDetails {
            splice_details: Some(SpliceDetails {
                candidates: vec![SpliceCandidate {
                    contribution: Some(SpliceContribution {
                        parameters: SpliceParameters::In {
                            amount_sats: 10_000,
                        },
                        estimated_fee_sats: 435,
                        feerate_sat_per_kwu: 500,
                        user_splice_id: Some(UserSpliceId(1)),
                    }),
                    status: SpliceCandidateStatus::WaitingOnQuiescence,
                }],
                confirmed_candidate: None,
                received_splice_locked_txid: None,
            }),
            ..usable_channel()
        };
        assert_eq!(
            channel_state(lsp(), &[wallet_splice], &[], false, false),
            (CoreChannel::Busy, None)
        );
    }

    #[test]
    fn splice_negotiated_records_txid_and_channel_ready_removes_record_and_confirms() {
        let kv = KvStore::in_memory();
        let id = UserSpliceId(11);
        let txid = Txid::from_byte_array([0xcd; 32]);
        let initial = SpliceInRecord {
            user_splice_id: id,
            rate: FeeRate::from_sat_per_kwu(500),
            contribution: None,
            state: SpliceInRecordState::Negotiating,
        };
        let backfilled = RecordedContribution {
            added: Sat(49_565),
            fee: Sat(435),
        };

        block_on(async {
            let activity = ActivityStore::new(kv.clone());
            kv.write_splice_in(&initial).await.unwrap();
            let started =
                on_splice_negotiated_with(&kv, &activity, Some(id), txid, None, None, 0, |_| {
                    Some(backfilled)
                })
                .await
                .unwrap();
            assert_eq!(started, Some(SpliceInEvent::Started { txid }));
            assert_eq!(
                kv.read_splice_in(id).await.unwrap(),
                Some(SpliceInRecord {
                    state: SpliceInRecordState::Signed {
                        candidates: vec![SpliceInCandidate {
                            txid,
                            contribution: Some(backfilled),
                        }],
                    },
                    ..initial
                })
            );

            let confirmed = on_channel_ready_with(&kv, &activity, Some(txid), None, None, 0)
                .await
                .unwrap();
            assert_eq!(confirmed, vec![SpliceInEvent::Confirmed { txid }]);
            assert_eq!(kv.read_splice_in(id).await.unwrap(), None);
        });
    }

    #[test]
    fn splice_negotiation_failed_removes_only_our_record() {
        let kv = KvStore::in_memory();
        let ours = UserSpliceId(12);
        let other = UserSpliceId(13);
        let record = SpliceInRecord {
            user_splice_id: ours,
            rate: FeeRate::from_sat_per_kwu(500),
            contribution: None,
            state: SpliceInRecordState::Negotiating,
        };

        block_on(async {
            let activity = ActivityStore::new(kv.clone());
            kv.write_splice_in(&record).await.unwrap();
            let other_event = on_splice_negotiation_failed_with(
                &kv,
                &activity,
                Some(other),
                Some(&SpliceFailureReason::PeerDisconnected),
            )
            .await
            .unwrap();
            assert_eq!(other_event, None);
            assert_eq!(kv.read_splice_in(ours).await.unwrap(), Some(record));

            let our_event = on_splice_negotiation_failed_with(
                &kv,
                &activity,
                Some(ours),
                Some(&SpliceFailureReason::CounterpartyAborted {
                    msg: UntrustedString("busy".to_string()),
                }),
            )
            .await
            .unwrap();
            assert_eq!(
                our_event,
                Some(SpliceInEvent::Failed {
                    reason: SpliceInFailure::CounterpartyAborted,
                })
            );
            assert_eq!(kv.read_splice_in(ours).await.unwrap(), None);
        });
    }

    #[test]
    fn the_driver_runs_on_each_event_that_can_make_a_splice_in_due() {
        let channel_id = ChannelId([1; 32]);
        let user_channel_id = UserChannelId(1);
        let txid = Txid::from_byte_array([2; 32]);
        let due = [
            Event::ChannelReady {
                channel_id,
                user_channel_id,
                counterparty_node_id: Some(lsp()),
                funding_txo: Some(OutPoint::new(txid, 0)),
            },
            Event::OnchainWalletSynced {
                txids: Vec::new(),
                tip_height: 1,
                txs: Vec::new(),
            },
            Event::PaymentReceived {
                payment_id: PaymentId([3; 32]),
                payment_hash: PaymentHash([4; 32]),
                amount_msat: 1_000,
                custom_records: Vec::new(),
                claim_id: None,
                counterparty_skimmed_fee_msat: None,
            },
            Event::SpliceDiscarded {
                channel_id,
                txid: Some(txid),
                reason: SpliceDiscardReason::Abandoned,
                user_splice_id: Some(UserSpliceId(1)),
            },
            Event::SpliceNegotiationFailed {
                channel_id,
                user_channel_id,
                counterparty_node_id: lsp(),
                reason: Some(SpliceFailureReason::PeerDisconnected),
                parameters: None,
                user_splice_id: Some(UserSpliceId(1)),
            },
        ];
        let not_due = [
            Event::ChannelClosed {
                channel_id,
                user_channel_id,
                counterparty_node_id: lsp(),
                reason: None,
                last_local_balance_msat: None,
                channel_funding_txo: None,
            },
            Event::SpliceNegotiated {
                channel_id,
                user_channel_id,
                counterparty_node_id: lsp(),
                new_funding_txo: OutPoint::new(txid, 0),
                user_splice_id: Some(UserSpliceId(1)),
            },
        ];
        for event in &due {
            assert!(runs_driver(event), "{event:?}");
        }
        for event in &not_due {
            assert!(!runs_driver(event), "{event:?}");
        }
    }

    #[test]
    fn splice_discarded_removes_record_and_emits_failure_for_every_reason() {
        let kv = KvStore::in_memory();
        let rate = FeeRate::from_sat_per_kwu(500);
        let cases = [
            (
                UserSpliceId(301),
                Txid::from_byte_array([0x31; 32]),
                SpliceDiscardReason::Abandoned,
                SpliceInFailure::Abandoned,
            ),
            (
                UserSpliceId(302),
                Txid::from_byte_array([0x32; 32]),
                SpliceDiscardReason::ChannelClosed,
                SpliceInFailure::Conflicted,
            ),
            (
                UserSpliceId(303),
                Txid::from_byte_array([0x33; 32]),
                SpliceDiscardReason::Conflicted,
                SpliceInFailure::Conflicted,
            ),
            (
                UserSpliceId(304),
                Txid::from_byte_array([0x34; 32]),
                SpliceDiscardReason::Superseded,
                SpliceInFailure::Superseded,
            ),
        ];

        block_on(async {
            for (id, txid, reason, expected_failure) in cases {
                kv.write_splice_in(&SpliceInRecord {
                    user_splice_id: id,
                    rate,
                    contribution: None,
                    state: signed(txid),
                })
                .await
                .unwrap();
                let activity = ActivityStore::new(kv.clone());
                let events = on_splice_discarded_with(
                    &kv,
                    &activity,
                    Some(id),
                    Some(txid),
                    reason,
                    0,
                    |_| SignedTxView::unseen(),
                )
                .await
                .unwrap();
                assert_eq!(
                    events,
                    vec![SpliceInEvent::Failed {
                        reason: expected_failure,
                    }]
                );
                assert_eq!(kv.read_splice_in(id).await.unwrap(), None);
            }

            let legacy_id = UserSpliceId(305);
            let legacy_txid = Txid::from_byte_array([0x35; 32]);
            kv.write_splice_in(&SpliceInRecord {
                user_splice_id: legacy_id,
                rate,
                contribution: None,
                state: signed(legacy_txid),
            })
            .await
            .unwrap();
            let activity = ActivityStore::new(kv.clone());
            let events = on_splice_discarded_with(
                &kv,
                &activity,
                None,
                Some(legacy_txid),
                SpliceDiscardReason::ChannelClosed,
                0,
                |_| SignedTxView::unseen(),
            )
            .await
            .unwrap();
            assert_eq!(
                events,
                vec![SpliceInEvent::Failed {
                    reason: SpliceInFailure::Conflicted,
                }]
            );
            assert_eq!(kv.read_splice_in(legacy_id).await.unwrap(), None);

            let unknown = on_splice_discarded_with(
                &kv,
                &activity,
                Some(UserSpliceId(999)),
                None,
                SpliceDiscardReason::Abandoned,
                0,
                |_| SignedTxView::unseen(),
            )
            .await
            .unwrap();
            assert_eq!(unknown, Vec::new());
        });
    }

    #[test]
    fn a_conflict_fails_a_signed_splice_in_only_once_it_is_6_blocks_deep() {
        let conflicted = OnchainTxStatus::Conflicted {
            by: Txid::from_byte_array([9; 32]),
            height: 100,
        };
        let confirmed = OnchainTxStatus::Confirmed {
            block_hash: BlockHash::all_zeros(),
            confirmations: 1,
            height: 101,
        };
        for tip in 100..105 {
            assert_eq!(
                classify_signed_status(Some(&conflicted), tip, false),
                SignedOutcome::Pending,
                "tip {tip}"
            );
        }
        // The conflict was reorged out and the splice confirmed instead.
        assert_eq!(
            classify_signed_status(Some(&confirmed), 101, false),
            SignedOutcome::Pending
        );
        assert_eq!(
            classify_signed_status(Some(&conflicted), 105, false),
            SignedOutcome::Conflicted
        );
        assert_eq!(
            classify_signed_status(Some(&conflicted), 105, true),
            SignedOutcome::Locked
        );
    }

    #[test]
    fn the_discard_of_a_replaced_round_leaves_the_splice_in_alone() {
        let kv = KvStore::in_memory();
        let id = UserSpliceId(15);
        let replaced = Txid::from_byte_array([0x0a; 32]);
        let current = Txid::from_byte_array([0x0b; 32]);
        let record = SpliceInRecord {
            user_splice_id: id,
            rate: FeeRate::from_sat_per_kwu(500),
            contribution: None,
            state: signed(current),
        };

        block_on(async {
            let activity = ActivityStore::new(kv.clone());
            kv.write_splice_in(&record).await.unwrap();
            let discard = |txid| {
                on_splice_discarded_with(
                    &kv,
                    &activity,
                    Some(id),
                    Some(txid),
                    SpliceDiscardReason::Abandoned,
                    0,
                    |_| SignedTxView::unseen(),
                )
            };
            assert_eq!(discard(replaced).await.unwrap(), Vec::new());
            assert_eq!(kv.read_splice_in(id).await.unwrap(), Some(record));
            assert_eq!(
                discard(current).await.unwrap(),
                vec![SpliceInEvent::Failed {
                    reason: SpliceInFailure::from(SpliceDiscardReason::Abandoned),
                }]
            );
        });
    }

    #[test]
    fn conflicted_signed_splice_in_removes_record_and_reports_conflicted() {
        let kv = KvStore::in_memory();
        let id = UserSpliceId(14);
        let txid = Txid::from_byte_array([0xef; 32]);
        let record = SpliceInRecord {
            user_splice_id: id,
            rate: FeeRate::from_sat_per_kwu(500),
            contribution: Some(RecordedContribution {
                added: Sat(49_565),
                fee: Sat(435),
            }),
            state: signed(txid),
        };

        block_on(async {
            let activity = ActivityStore::new(kv.clone());
            kv.write_splice_in(&record).await.unwrap();
            let records = kv.list_splice_ins().await.unwrap().records;
            let events = reconcile_signed_records(&kv, &activity, &records, 0, |seen| {
                assert_eq!(seen, txid);
                SignedTxView {
                    delta: None,
                    outcome: SignedOutcome::Conflicted,
                    status: None,
                }
            })
            .await
            .unwrap();
            assert_eq!(
                events,
                vec![SpliceInEvent::Failed {
                    reason: SpliceInFailure::Conflicted,
                }]
            );
            assert_eq!(kv.read_splice_in(id).await.unwrap(), None);
        });
    }

    #[test]
    fn undecodable_splice_in_record_is_passed_over_by_events_and_driver() {
        let kv = KvStore::in_memory();
        let corrupt_id = UserSpliceId(99);
        let key = kv::user_splice_id_key(corrupt_id);
        let txid = Txid::from_byte_array([0x44; 32]);
        let snapshot = NodeSnapshot {
            tip: 100,
            now: NOW,
            channels: vec![usable_channel()],
            has_negotiating_send: false,
            has_open_bump_claims: false,
            unspent: Vec::new(),
            funding_fee_rate: FeeRate::from(SatPerVb::new(2).unwrap()),
        };

        block_on(async {
            let activity = ActivityStore::new(kv.clone());
            kv.write(kv::PRIMARY, kv::SPLICE_INS_SECONDARY, &key, vec![0])
                .await
                .unwrap();

            assert_eq!(
                on_splice_negotiated_with(
                    &kv,
                    &activity,
                    Some(corrupt_id),
                    txid,
                    None,
                    None,
                    0,
                    |_| None,
                )
                .await
                .unwrap(),
                None
            );
            assert_eq!(
                on_splice_negotiation_failed_with(
                    &kv,
                    &activity,
                    Some(corrupt_id),
                    Some(&SpliceFailureReason::LocallyCanceled),
                )
                .await
                .unwrap(),
                None
            );
            assert_eq!(
                on_splice_discarded_with(
                    &kv,
                    &activity,
                    Some(corrupt_id),
                    Some(txid),
                    SpliceDiscardReason::Abandoned,
                    0,
                    |_| SignedTxView::unseen(),
                )
                .await
                .unwrap(),
                Vec::new()
            );
            drive_with(
                &kv,
                config(),
                snapshot,
                &mut LastHold::default(),
                || Ok(UserSpliceId(100)),
                |_, _, _, _, _| async { panic!("empty coins must not call splice_in_with_inputs") },
            )
            .await
            .unwrap();

            assert_eq!(
                kv.read_optional(kv::PRIMARY, kv::SPLICE_INS_SECONDARY, &key)
                    .await
                    .unwrap(),
                Some(vec![0])
            );
        });
    }

    #[test]
    fn replay_event_backfills_contribution_and_removes_discarded_splice_ins() {
        let kv = KvStore::in_memory();
        let id = UserSpliceId(105);
        let discarded_id = UserSpliceId(106);
        let txid = Txid::from_byte_array([0x55; 32]);
        let discarded_txid = Txid::from_byte_array([0x66; 32]);
        let rate = FeeRate::from_sat_per_kwu(500);
        let channel = ChannelDetails {
            splice_details: Some(SpliceDetails {
                candidates: vec![SpliceCandidate {
                    contribution: Some(SpliceContribution {
                        parameters: SpliceParameters::In {
                            amount_sats: 49_565,
                        },
                        estimated_fee_sats: 435,
                        feerate_sat_per_kwu: 500,
                        user_splice_id: Some(id),
                    }),
                    status: negotiated(0x55),
                }],
                confirmed_candidate: None,
                received_splice_locked_txid: None,
            }),
            ..usable_channel()
        };
        let negotiated = Event::SpliceNegotiated {
            channel_id: channel.channel_id,
            user_channel_id: channel.user_channel_id,
            counterparty_node_id: lsp(),
            new_funding_txo: OutPoint::new(txid, 0),
            user_splice_id: Some(id),
        };
        let discarded = Event::SpliceDiscarded {
            channel_id: channel.channel_id,
            txid: Some(discarded_txid),
            reason: SpliceDiscardReason::Abandoned,
            user_splice_id: Some(discarded_id),
        };

        block_on(async {
            kv.write_splice_in(&SpliceInRecord {
                user_splice_id: id,
                rate,
                contribution: None,
                state: SpliceInRecordState::Negotiating,
            })
            .await
            .unwrap();
            kv.write_splice_in(&SpliceInRecord {
                user_splice_id: discarded_id,
                rate,
                contribution: None,
                state: signed(discarded_txid),
            })
            .await
            .unwrap();

            let activity = ActivityStore::new(kv.clone());
            replay_event(&kv, &activity, std::slice::from_ref(&channel), &negotiated)
                .await
                .unwrap();
            replay_event(&kv, &activity, std::slice::from_ref(&channel), &discarded)
                .await
                .unwrap();

            assert_eq!(
                kv.read_splice_in(id).await.unwrap(),
                Some(SpliceInRecord {
                    user_splice_id: id,
                    rate,
                    contribution: None,
                    state: SpliceInRecordState::Signed {
                        candidates: vec![SpliceInCandidate {
                            txid,
                            contribution: Some(RecordedContribution {
                                added: Sat(49_565),
                                fee: Sat(435),
                            }),
                        }],
                    },
                })
            );
            assert_eq!(kv.read_splice_in(discarded_id).await.unwrap(), None);
        });
    }

    #[test]
    fn a_negotiating_onchain_send_holds_back_a_splice_in_and_emits_no_fee_hold() {
        assert_eq!(
            channel_state(lsp(), &[usable_channel()], &[], true, false),
            (CoreChannel::Busy, None)
        );
        assert_eq!(
            channel_state(lsp(), &[], &[], true, false),
            (CoreChannel::Unavailable, None)
        );

        let kv = KvStore::in_memory();
        let mut last_hold = LastHold::default();
        let blocked = NodeSnapshot {
            has_negotiating_send: true,
            ..due_snapshot()
        };
        block_on(async {
            assert_eq!(
                drive_held(&kv, config(), blocked, &mut last_hold).await,
                None
            );
            let small_blocked = NodeSnapshot {
                has_negotiating_send: true,
                ..held_snapshot(
                    vec![usable_channel()],
                    vec![confirmed_utxo(0, 600, false)],
                    253,
                )
            };
            assert_eq!(
                drive_held(&kv, config(), small_blocked, &mut last_hold).await,
                None
            );
            assert!(starts_at(&kv, 100).await);
        });
        assert!(has_unrounded_send(&[UserSpliceId(1)], |_| false));
        assert!(!has_unrounded_send(&[UserSpliceId(1)], |_| true));
    }

    #[test]
    fn an_open_bump_claim_holds_back_a_splice_in_until_it_clears() {
        assert_eq!(
            channel_state(lsp(), &[usable_channel()], &[], false, true),
            (CoreChannel::Busy, None)
        );
        assert_eq!(
            channel_state(lsp(), &[], &[], false, true),
            (CoreChannel::Unavailable, None)
        );

        let kv = KvStore::in_memory();
        let mut last_hold = LastHold::default();
        block_on(async {
            for (has_open_bump_claims, starts) in [(true, false), (false, true)] {
                let snapshot = NodeSnapshot {
                    has_open_bump_claims,
                    ..due_snapshot()
                };
                let decided = decide_on(&kv, config(), &snapshot, &mut last_hold)
                    .await
                    .unwrap();
                assert_eq!(matches!(decided, Decided::Start(_)), starts);
                assert!(matches!(decided, Decided::Start(_) | Decided::Hold(None)));
            }
            // Over the fee-rate limit, a ready channel raises a fee hold.
            for (has_open_bump_claims, raises) in [(true, false), (false, true)] {
                let snapshot = NodeSnapshot {
                    has_open_bump_claims,
                    ..held_snapshot(
                        vec![usable_channel()],
                        vec![confirmed_utxo(0, 50_000, false)],
                        1_000_000,
                    )
                };
                let event = drive_held(&kv, config(), snapshot, &mut last_hold).await;
                assert_eq!(matches!(event, Some(SpliceInEvent::Held { .. })), raises);
                assert_eq!(event.is_some(), raises);
            }
        });
    }

    /// The chain as the node would report it, one view per transaction.
    #[derive(Default)]
    struct Chain {
        best_height: u32,
        statuses: Vec<(Txid, OnchainTxStatus)>,
    }

    impl Chain {
        fn status(&self, txid: Txid) -> Option<OnchainTxStatus> {
            self.statuses
                .iter()
                .find_map(|(known, status)| (*known == txid).then(|| status.clone()))
        }

        fn view(&self, txid: Txid) -> SignedTxView {
            let status = self.status(txid);
            SignedTxView {
                delta: None,
                outcome: classify_signed_status(status.as_ref(), self.best_height, false),
                status,
            }
        }
    }

    impl ActivitySource for Chain {
        fn best_block_height(&self) -> u32 {
            self.best_height
        }

        fn is_claim_committed(
            &self,
            _payment_hash: PaymentHash,
            _claim_id: PaymentId,
        ) -> Result<bool, NodeError> {
            Ok(false)
        }

        fn list_balances(&self) -> BalanceDetails {
            BalanceDetails {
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

        fn onchain_tx_record(
            &self,
            _: &PaymentId,
        ) -> Result<Option<tender_ldk_engine::payment::PaymentDetails>, NodeError> {
            Ok(None)
        }

        fn payment_record(&self, _: &PaymentId) -> Result<Option<PaymentRecord>, NodeError> {
            Ok(None)
        }

        fn tx_status(&self, txid: &Txid) -> Option<OnchainTxStatus> {
            self.status(*txid)
        }

        fn tx_wallet_delta(&self, _: &Txid) -> Option<WalletTxDelta> {
            None
        }
    }

    fn confirmed(confirmations: u32) -> OnchainTxStatus {
        OnchainTxStatus::Confirmed {
            block_hash: BlockHash::all_zeros(),
            confirmations,
            height: 100,
        }
    }

    fn conflicted_at(height: u32) -> OnchainTxStatus {
        OnchainTxStatus::Conflicted {
            by: txid(0xff),
            height,
        }
    }

    const SPLICE_ID: UserSpliceId = UserSpliceId(77);

    fn contribution(added: u64) -> RecordedContribution {
        RecordedContribution {
            added: Sat(added),
            fee: Sat(100),
        }
    }

    /// Signs `rounds` of one splice-in in order, as the event loop does.
    async fn signed_rounds(kv: &KvStore, activity: &ActivityStore, rounds: &[(u8, u64)]) {
        kv.write_splice_in(&SpliceInRecord {
            user_splice_id: SPLICE_ID,
            rate: FeeRate::from_sat_per_kwu(500),
            contribution: None,
            state: SpliceInRecordState::Negotiating,
        })
        .await
        .unwrap();
        for &(byte, added) in rounds {
            on_splice_negotiated_with(
                kv,
                activity,
                Some(SPLICE_ID),
                txid(byte),
                None,
                None,
                0,
                |_| Some(contribution(added)),
            )
            .await
            .unwrap();
        }
    }

    /// One on-chain sync in the event loop's order: the activity hook, then reconciliation.
    async fn sync(kv: &KvStore, activity: &ActivityStore, chain: &Chain) -> Vec<SpliceInEvent> {
        let synced = Event::OnchainWalletSynced {
            txids: Vec::new(),
            tip_height: chain.best_height,
            txs: Vec::new(),
        };
        handle_node_event_with(kv, activity, chain, &synced, 0)
            .await
            .unwrap();
        let records = kv.list_splice_ins().await.unwrap().records;
        reconcile_signed_records(kv, activity, &records, chain.best_height, |txid| {
            chain.view(txid)
        })
        .await
        .unwrap()
    }

    /// The `si_` row's txid, status, amount added and whether it is finalised.
    async fn row(activity: &ActivityStore) -> (Txid, SpliceInActivityStatus, Msat, bool) {
        let entry = activity
            .read_entry(ActivityId::SpliceIn(tender_core::activity::UserSpliceId(
                SPLICE_ID.0,
            )))
            .await
            .unwrap()
            .unwrap();
        let ActivityKind::SpliceIn {
            added,
            status,
            txid: Some(txid),
            ..
        } = entry.kind
        else {
            panic!("{entry:?}");
        };
        (txid, status, added, entry.finalized)
    }

    async fn candidate_txids(kv: &KvStore) -> Vec<Txid> {
        match kv.read_splice_in(SPLICE_ID).await.unwrap().unwrap().state {
            SpliceInRecordState::Negotiating => Vec::new(),
            SpliceInRecordState::Signed { candidates } => {
                candidates.iter().map(|candidate| candidate.txid).collect()
            }
        }
    }

    #[test]
    fn an_original_that_beats_its_fee_bump_while_offline_is_the_one_recorded() {
        let kv = KvStore::in_memory();
        block_on(async {
            let activity = ActivityStore::new(kv.clone());
            signed_rounds(&kv, &activity, &[(1, 10_000), (2, 9_000)]).await;
            let chain = Chain {
                best_height: 105,
                statuses: vec![(txid(1), confirmed(6)), (txid(2), conflicted_at(100))],
            };
            assert_eq!(sync(&kv, &activity, &chain).await, Vec::new());
            assert_eq!(
                row(&activity).await,
                (
                    txid(1),
                    SpliceInActivityStatus::Confirmed,
                    Msat(10_000_000),
                    true
                )
            );
        });
    }

    #[test]
    fn a_splice_in_confirmed_on_a_channel_that_never_locks_it_finalises_6_blocks_deep() {
        let kv = KvStore::in_memory();
        block_on(async {
            let activity = ActivityStore::new(kv.clone());
            signed_rounds(&kv, &activity, &[(1, 10_000)]).await;
            for (depth, finalized) in [(5, false), (6, true)] {
                let chain = Chain {
                    best_height: 99 + depth,
                    statuses: vec![(txid(1), confirmed(depth))],
                };
                assert_eq!(sync(&kv, &activity, &chain).await, Vec::new());
                assert_eq!(row(&activity).await.3, finalized, "{depth} deep");
            }
        });
    }

    #[test]
    fn a_splice_in_fails_only_when_every_candidate_is_conflicted() {
        let kv = KvStore::in_memory();
        block_on(async {
            let activity = ActivityStore::new(kv.clone());
            signed_rounds(&kv, &activity, &[(1, 10_000), (2, 9_000)]).await;
            let one = Chain {
                best_height: 105,
                statuses: vec![(txid(2), conflicted_at(100))],
            };
            assert_eq!(sync(&kv, &activity, &one).await, Vec::new());
            assert!(!row(&activity).await.3);

            let both = Chain {
                best_height: 105,
                statuses: vec![(txid(1), conflicted_at(100)), (txid(2), conflicted_at(100))],
            };
            assert_eq!(
                sync(&kv, &activity, &both).await,
                vec![SpliceInEvent::Failed {
                    reason: SpliceInFailure::Conflicted,
                }]
            );
            assert_eq!(
                row(&activity).await,
                (
                    txid(2),
                    SpliceInActivityStatus::Conflicted,
                    Msat(9_000_000),
                    true
                )
            );
            assert_eq!(kv.read_splice_in(SPLICE_ID).await.unwrap(), None);
        });
    }

    #[test]
    fn a_fee_bump_that_locks_is_recorded_with_its_own_contribution() {
        let kv = KvStore::in_memory();
        block_on(async {
            let activity = ActivityStore::new(kv.clone());
            signed_rounds(&kv, &activity, &[(1, 10_000), (2, 9_000)]).await;
            let events = on_channel_ready_with(&kv, &activity, Some(txid(2)), None, None, 0)
                .await
                .unwrap();
            assert_eq!(events, vec![SpliceInEvent::Confirmed { txid: txid(2) }]);
            assert_eq!(
                row(&activity).await,
                (
                    txid(2),
                    SpliceInActivityStatus::Unconfirmed,
                    Msat(9_000_000),
                    false
                )
            );
        });
    }

    #[test]
    fn an_original_that_locks_over_its_fee_bump_is_recorded_with_its_own_contribution() {
        for by_channel_ready in [true, false] {
            let kv = KvStore::in_memory();
            block_on(async {
                let activity = ActivityStore::new(kv.clone());
                signed_rounds(&kv, &activity, &[(1, 10_000), (2, 9_000)]).await;
                let events = if by_channel_ready {
                    on_channel_ready_with(&kv, &activity, Some(txid(1)), None, None, 0)
                        .await
                        .unwrap()
                } else {
                    let records = kv.list_splice_ins().await.unwrap().records;
                    reconcile_signed_records(&kv, &activity, &records, 100, |id| SignedTxView {
                        outcome: if id == txid(1) {
                            SignedOutcome::Locked
                        } else {
                            SignedOutcome::Pending
                        },
                        ..SignedTxView::unseen()
                    })
                    .await
                    .unwrap()
                };
                assert_eq!(events, vec![SpliceInEvent::Confirmed { txid: txid(1) }]);
                assert_eq!(
                    row(&activity).await,
                    (
                        txid(1),
                        SpliceInActivityStatus::Unconfirmed,
                        Msat(10_000_000),
                        false
                    )
                );
                assert_eq!(kv.read_splice_in(SPLICE_ID).await.unwrap(), None);
            });
        }
    }

    #[test]
    fn a_replayed_round_ldk_no_longer_lists_keeps_its_contribution() {
        let kv = KvStore::in_memory();
        block_on(async {
            let activity = ActivityStore::new(kv.clone());
            signed_rounds(&kv, &activity, &[(1, 10_000)]).await;
            let before = kv.read_splice_in(SPLICE_ID).await.unwrap();
            on_splice_negotiated_with(
                &kv,
                &activity,
                Some(SPLICE_ID),
                txid(1),
                None,
                None,
                0,
                |_| None,
            )
            .await
            .unwrap();
            assert_eq!(kv.read_splice_in(SPLICE_ID).await.unwrap(), before);
        });
    }

    #[test]
    fn a_confirmation_lock_or_partial_discard_does_not_recreate_a_folded_row() {
        #[derive(Clone, Copy, Debug)]
        enum Mode {
            ConfirmSync,
            Lock,
            PartialDiscard,
        }
        for mode in [Mode::ConfirmSync, Mode::Lock, Mode::PartialDiscard] {
            let kv = KvStore::in_memory();
            block_on(async {
                let activity = ActivityStore::new(kv.clone());
                let state = match mode {
                    Mode::ConfirmSync | Mode::Lock => signed(txid(1)),
                    Mode::PartialDiscard => SpliceInRecordState::Signed {
                        candidates: vec![
                            SpliceInCandidate {
                                txid: txid(1),
                                contribution: Some(contribution(10_000)),
                            },
                            SpliceInCandidate {
                                txid: txid(2),
                                contribution: Some(contribution(9_000)),
                            },
                        ],
                    },
                };
                // A signed record with no row, as folding leaves it.
                kv.write_splice_in(&SpliceInRecord {
                    user_splice_id: SPLICE_ID,
                    rate: FeeRate::from_sat_per_kwu(500),
                    contribution: Some(contribution(10_000)),
                    state,
                })
                .await
                .unwrap();
                match mode {
                    Mode::ConfirmSync => {
                        let chain = Chain {
                            best_height: 105,
                            statuses: vec![(txid(1), confirmed(6))],
                        };
                        assert_eq!(sync(&kv, &activity, &chain).await, Vec::new());
                    }
                    Mode::Lock => {
                        assert_eq!(
                            on_channel_ready_with(&kv, &activity, Some(txid(1)), None, None, 0)
                                .await
                                .unwrap(),
                            vec![SpliceInEvent::Confirmed { txid: txid(1) }]
                        );
                        assert_eq!(kv.read_splice_in(SPLICE_ID).await.unwrap(), None);
                    }
                    Mode::PartialDiscard => {
                        let chain = Chain {
                            best_height: 105,
                            statuses: vec![(txid(1), confirmed(6))],
                        };
                        let events = on_splice_discarded_with(
                            &kv,
                            &activity,
                            Some(SPLICE_ID),
                            Some(txid(2)),
                            SpliceDiscardReason::Conflicted,
                            chain.best_height,
                            |txid| chain.view(txid),
                        )
                        .await
                        .unwrap();
                        assert_eq!(events, Vec::new());
                        assert_eq!(candidate_txids(&kv).await, vec![txid(1)]);
                    }
                }
                let id = ActivityId::SpliceIn(tender_core::activity::UserSpliceId(SPLICE_ID.0));
                assert_eq!(
                    activity.read_entry(id).await.unwrap(),
                    None,
                    "mode {mode:?}"
                );
            });
        }
    }

    #[test]
    fn a_failed_fee_bump_and_a_discard_naming_no_txid_keep_the_signed_candidates() {
        let kv = KvStore::in_memory();
        block_on(async {
            let activity = ActivityStore::new(kv.clone());
            signed_rounds(&kv, &activity, &[(1, 10_000)]).await;
            let before = row(&activity).await;
            let failed = on_splice_negotiation_failed_with(
                &kv,
                &activity,
                Some(SPLICE_ID),
                Some(&SpliceFailureReason::PeerDisconnected),
            )
            .await
            .unwrap();
            assert_eq!(failed, None);
            let discarded = on_splice_discarded_with(
                &kv,
                &activity,
                Some(SPLICE_ID),
                None,
                SpliceDiscardReason::Abandoned,
                0,
                |_| SignedTxView::unseen(),
            )
            .await
            .unwrap();
            assert_eq!(discarded, Vec::new());
            assert_eq!(candidate_txids(&kv).await, vec![txid(1)]);
            assert_eq!(row(&activity).await, before);
        });
    }

    #[test]
    fn a_partial_discard_writes_the_remaining_candidates_status_before_the_record() {
        let memory = Arc::new(crate::kv::Memory::default());
        let kv = KvStore::from_store(PaginatedKVStoreSyncWrapper(Arc::clone(&memory)));
        let unreadable_rows =
            crate::kv::kv_failing_reads(memory, ACTIVITY_SECONDARY, io::ErrorKind::Other);
        let chain = Chain {
            best_height: 102,
            statuses: vec![(txid(1), confirmed(3))],
        };
        block_on(async {
            let activity = ActivityStore::new(kv.clone());
            signed_rounds(&kv, &activity, &[(1, 10_000), (2, 9_000)]).await;
            let discard = async |kv: &KvStore, activity: &ActivityStore| {
                on_splice_discarded_with(
                    kv,
                    activity,
                    None,
                    Some(txid(2)),
                    SpliceDiscardReason::Superseded,
                    chain.best_height,
                    |txid| chain.view(txid),
                )
                .await
            };

            let broken = ActivityStore::new(unreadable_rows.clone());
            assert!(matches!(
                discard(&unreadable_rows, &broken).await,
                Err(SpliceInStoreError::Activity { .. })
            ));
            assert_eq!(candidate_txids(&kv).await, vec![txid(1), txid(2)]);

            assert_eq!(discard(&kv, &activity).await.unwrap(), Vec::new());
            assert_eq!(candidate_txids(&kv).await, vec![txid(1)]);
            assert_eq!(
                row(&activity).await,
                (
                    txid(1),
                    SpliceInActivityStatus::Confirmed,
                    Msat(10_000_000),
                    false
                )
            );
        });
    }

    #[test]
    fn a_contribution_is_taken_only_from_the_signed_candidate_it_names() {
        let ours = |status, id| SpliceCandidate {
            contribution: Some(SpliceContribution {
                parameters: SpliceParameters::In { amount_sats: 9_000 },
                estimated_fee_sats: 100,
                feerate_sat_per_kwu: 500,
                user_splice_id: Some(id),
            }),
            status,
        };
        let find = |candidate| {
            find_contribution_in_channels(
                &[ChannelDetails {
                    splice_details: Some(SpliceDetails {
                        candidates: vec![candidate],
                        confirmed_candidate: None,
                        received_splice_locked_txid: None,
                    }),
                    ..usable_channel()
                }],
                SPLICE_ID,
                txid(1),
            )
        };
        assert_eq!(
            find(ours(negotiated(1), SPLICE_ID)),
            Some(contribution(9_000))
        );
        assert_eq!(find(ours(negotiated(2), SPLICE_ID)), None);
        assert_eq!(find(ours(negotiated(1), UserSpliceId(1))), None);
        assert_eq!(
            find(ours(SpliceCandidateStatus::WaitingOnQuiescence, SPLICE_ID)),
            None
        );
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "tests contribution backfill across both negotiation-failed and discarded races"
    )]
    fn drive_contribution_backfill_after_negotiation_failed_and_discarded_races() {
        // Case 1: SpliceNegotiationFailed arrives before drive_with_activity stamps contribution.
        let kv = KvStore::in_memory();
        let activity = ActivityStore::new(kv.clone());
        let mut last_hold = LastHold::default();
        let uid = UserSpliceId(501);
        let contrib = SpliceContribution {
            parameters: SpliceParameters::In {
                amount_sats: 49_500,
            },
            estimated_fee_sats: 500,
            feerate_sat_per_kwu: 500,
            user_splice_id: Some(uid),
        };
        block_on(async {
            let kv_race = kv.clone();
            let act_race = activity.clone();
            let res = drive_with_activity(
                &kv,
                &activity,
                config(),
                due_snapshot(),
                &mut last_hold,
                || Ok(uid),
                move |_, _, _, _, id| async move {
                    let ev = on_splice_negotiation_failed_with(
                        &kv_race,
                        &act_race,
                        Some(id),
                        Some(&SpliceFailureReason::PeerDisconnected),
                    )
                    .await
                    .unwrap();
                    assert!(matches!(ev, Some(SpliceInEvent::Failed { .. })));
                    // Record was deleted and no activity row written yet since contribution was None.
                    assert_eq!(kv_race.read_splice_in(id).await.unwrap(), None);
                    assert_eq!(
                        act_race
                            .read_entry(ActivityId::SpliceIn(tender_core::activity::UserSpliceId(
                                id.0
                            )))
                            .await
                            .unwrap(),
                        None
                    );
                    Ok(Ok(contrib))
                },
            )
            .await
            .unwrap();
            assert_eq!(res, None);
            assert_eq!(kv.read_splice_in(uid).await.unwrap(), None);
            let entry = activity
                .read_entry(ActivityId::SpliceIn(tender_core::activity::UserSpliceId(
                    uid.0,
                )))
                .await
                .unwrap()
                .expect("failed row created via contribution backfill");
            assert!(entry.finalized);
            assert_eq!(
                entry.kind,
                ActivityKind::SpliceIn {
                    added: Msat(49_500_000),
                    confirmations: 0,
                    fee: Msat(500_000),
                    status: SpliceInActivityStatus::Failed,
                    txid: None,
                    user_splice_id: tender_core::activity::UserSpliceId(uid.0),
                }
            );
        });

        // Case 2: SpliceNegotiated + SpliceDiscarded arrive before drive_with_activity stamps contribution.
        let kv2 = KvStore::in_memory();
        let activity2 = ActivityStore::new(kv2.clone());
        let mut last_hold2 = LastHold::default();
        let uid2 = UserSpliceId(502);
        let contrib2 = SpliceContribution {
            parameters: SpliceParameters::In {
                amount_sats: 49_400,
            },
            estimated_fee_sats: 600,
            feerate_sat_per_kwu: 500,
            user_splice_id: Some(uid2),
        };
        block_on(async {
            let kv_race = kv2.clone();
            let act_race = activity2.clone();
            let res = drive_with_activity(
                &kv2,
                &activity2,
                config(),
                due_snapshot(),
                &mut last_hold2,
                || Ok(uid2),
                move |_, _, _, _, id| async move {
                    let _ = on_splice_negotiated_with(
                        &kv_race,
                        &act_race,
                        Some(id),
                        txid(0x52),
                        None,
                        None,
                        100,
                        |_| None,
                    )
                    .await
                    .unwrap();
                    let evs = on_splice_discarded_with(
                        &kv_race,
                        &act_race,
                        Some(id),
                        Some(txid(0x52)),
                        SpliceDiscardReason::Conflicted,
                        100,
                        |_| SignedTxView::unseen(),
                    )
                    .await
                    .unwrap();
                    assert_eq!(evs.len(), 1);
                    assert_eq!(kv_race.read_splice_in(id).await.unwrap(), None);
                    Ok(Ok(contrib2))
                },
            )
            .await
            .unwrap();
            assert_eq!(res, None);
            assert_eq!(kv2.read_splice_in(uid2).await.unwrap(), None);
            let entry = activity2
                .read_entry(ActivityId::SpliceIn(tender_core::activity::UserSpliceId(
                    uid2.0,
                )))
                .await
                .unwrap()
                .expect("discarded row backfilled");
            assert!(entry.finalized);
            assert_eq!(
                entry.kind,
                ActivityKind::SpliceIn {
                    added: Msat(49_400_000),
                    confirmations: 0,
                    fee: Msat(600_000),
                    status: SpliceInActivityStatus::Conflicted,
                    txid: Some(txid(0x52)),
                    user_splice_id: tender_core::activity::UserSpliceId(uid2.0),
                }
            );
        });
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "tests contribution backfill when Signed and zero-conf ChannelReady race ahead of drive"
    )]
    fn drive_contribution_backfill_after_signed_and_zero_conf_channel_ready_race() {
        let kv = KvStore::in_memory();
        let activity = ActivityStore::new(kv.clone());
        let mut last_hold = LastHold::default();
        let uid = UserSpliceId(503);
        let contrib = SpliceContribution {
            parameters: SpliceParameters::In {
                amount_sats: 49_200,
            },
            estimated_fee_sats: 800,
            feerate_sat_per_kwu: 500,
            user_splice_id: Some(uid),
        };
        let whole_tx_delta = WalletTxDelta {
            sent_sats: 50_000,
            received_sats: 0,
            fee_sats: Some(2_500),
            is_canonical: true,
        };
        block_on(async {
            let kv_race = kv.clone();
            let act_race = activity.clone();
            drive_with_activity(
                &kv,
                &activity,
                config(),
                due_snapshot(),
                &mut last_hold,
                || Ok(uid),
                move |_, _, _, _, id| async move {
                    // SpliceNegotiated arrives with channel no longer listing contribution,
                    // followed immediately by zero-conf ChannelReady removing the record.
                    let _ = on_splice_negotiated_with(
                        &kv_race,
                        &act_race,
                        Some(id),
                        txid(0x53),
                        Some(OnchainTxStatus::Confirmed {
                            block_hash: tender_ldk_engine::bitcoin::BlockHash::from_byte_array(
                                [0x53; 32],
                            ),
                            confirmations: 2,
                            height: 100,
                        }),
                        Some(whole_tx_delta),
                        101,
                        |_| None,
                    )
                    .await
                    .unwrap();
                    let mut ready_events = Vec::new();
                    {
                        let _guard = kv_race.splice_in_lock.lock().await;
                        on_channel_ready_locked(
                            &kv_race,
                            &act_race,
                            Some(txid(0x53)),
                            |_| {
                                (
                                    Some(OnchainTxStatus::Confirmed {
                                        block_hash:
                                            tender_ldk_engine::bitcoin::BlockHash::from_byte_array(
                                                [0x53; 32],
                                            ),
                                        confirmations: 2,
                                        height: 100,
                                    }),
                                    Some(whole_tx_delta),
                                    101,
                                )
                            },
                            &mut ready_events,
                        )
                        .await
                        .unwrap();
                    }
                    assert_eq!(
                        ready_events,
                        vec![SpliceInEvent::Confirmed { txid: txid(0x53) }]
                    );
                    assert_eq!(kv_race.read_splice_in(id).await.unwrap(), None);
                    Ok(Ok(contrib))
                },
            )
            .await
            .unwrap();

            assert_eq!(kv.read_splice_in(uid).await.unwrap(), None);
            let entry = activity
                .read_entry(ActivityId::SpliceIn(tender_core::activity::UserSpliceId(
                    uid.0,
                )))
                .await
                .unwrap()
                .expect("confirmed row preserved and backfilled");
            assert_eq!(
                entry.kind,
                ActivityKind::SpliceIn {
                    added: Msat(49_200_000),
                    confirmations: 2,
                    fee: Msat(800_000),
                    status: SpliceInActivityStatus::Confirmed,
                    txid: Some(txid(0x53)),
                    user_splice_id: tender_core::activity::UserSpliceId(uid.0),
                }
            );
        });
    }

    #[test]
    fn splice_discarded_matches_txid_without_user_splice_id_and_skips_unmatched() {
        let kv = KvStore::in_memory();
        let activity = ActivityStore::new(kv.clone());
        block_on(async {
            signed_rounds(&kv, &activity, &[(0x61, 12_000)]).await;

            // Unmatched txid-only discard must skip node view queries completely.
            let mut unmatched_events = Vec::new();
            let mut queried = false;
            {
                let _guard = kv.splice_in_lock.lock().await;
                on_splice_discarded_locked(
                    &kv,
                    &activity,
                    None,
                    Some(txid(0x99)),
                    SpliceDiscardReason::Abandoned,
                    |_| {
                        queried = true;
                        SignedViews::default()
                    },
                    &mut unmatched_events,
                )
                .await
                .unwrap();
            }
            assert!(!queried);
            assert_eq!(unmatched_events, []);
            assert_eq!(candidate_txids(&kv).await, vec![txid(0x61)]);

            // Matched txid-only discard (user_splice_id: None) resolves the signed candidate.
            let events = on_splice_discarded_with(
                &kv,
                &activity,
                None,
                Some(txid(0x61)),
                SpliceDiscardReason::Abandoned,
                100,
                |_| SignedTxView::unseen(),
            )
            .await
            .unwrap();
            assert_eq!(
                events,
                vec![SpliceInEvent::Failed {
                    reason: SpliceInFailure::Abandoned,
                }]
            );
            assert_eq!(kv.read_splice_in(SPLICE_ID).await.unwrap(), None);
        });
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "verifies both FailBefore read/remove and FailAfter remove on refused splice-in cleanup"
    )]
    fn refused_splice_in_cleanup_retries_after_transient_kv_error_and_clears_negotiating() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use tender_ldk_engine::lightning::io;
        use tender_ldk_engine::lightning::util::persist::{
            KVStoreSync, PageToken, PaginatedKVStoreSync, PaginatedKVStoreSyncWrapper,
            PaginatedListResponse,
        };

        use crate::kv::Memory;

        struct CleanupFaultStore {
            memory: Arc<Memory>,
            fail_read: AtomicBool,
            fail_remove_before: AtomicBool,
            fail_remove_after: AtomicBool,
        }

        impl KVStoreSync for CleanupFaultStore {
            fn read(&self, p: &str, s: &str, k: &str) -> io::Result<Vec<u8>> {
                if s == crate::kv::SPLICE_INS_SECONDARY
                    && self.fail_read.swap(false, Ordering::SeqCst)
                {
                    return Err(io::Error::new(
                        io::ErrorKind::Other,
                        "transient splice-in read failure",
                    ));
                }
                self.memory.read(p, s, k)
            }
            fn write(&self, p: &str, s: &str, k: &str, buf: Vec<u8>) -> io::Result<()> {
                self.memory.write(p, s, k, buf)
            }
            fn remove(&self, p: &str, s: &str, k: &str, lazy: bool) -> io::Result<()> {
                if s == crate::kv::SPLICE_INS_SECONDARY
                    && self.fail_remove_before.swap(false, Ordering::SeqCst)
                {
                    return Err(io::Error::new(
                        io::ErrorKind::Other,
                        "transient splice-in remove failure before delete",
                    ));
                }
                let res = self.memory.remove(p, s, k, lazy);
                if res.is_ok()
                    && s == crate::kv::SPLICE_INS_SECONDARY
                    && self.fail_remove_after.swap(false, Ordering::SeqCst)
                {
                    return Err(io::Error::new(
                        io::ErrorKind::Other,
                        "transient splice-in remove failure after delete",
                    ));
                }
                res
            }
            fn list(&self, p: &str, s: &str) -> io::Result<Vec<String>> {
                self.memory.list(p, s)
            }
        }

        impl PaginatedKVStoreSync for CleanupFaultStore {
            fn list_paginated(
                &self,
                p: &str,
                s: &str,
                token: Option<PageToken>,
            ) -> io::Result<PaginatedListResponse> {
                self.memory.list_paginated(p, s, token)
            }
        }

        impl tender_ldk_engine::io::BatchKVStoreSync for CleanupFaultStore {
            fn write_batch(&self, ops: Vec<tender_ldk_engine::io::BatchOp>) -> io::Result<()> {
                self.memory.write_batch(ops)
            }
        }

        block_on(async {
            // Case 1: SpliceContributionMismatch + transient read failure -> transient remove
            // failure -> retry clears Negotiating and emits ContributionMismatch without stranding.
            let store = Arc::new(CleanupFaultStore {
                memory: Arc::new(Memory::default()),
                fail_read: AtomicBool::new(false),
                fail_remove_before: AtomicBool::new(false),
                fail_remove_after: AtomicBool::new(false),
            });
            let kv = KvStore::from_store(PaginatedKVStoreSyncWrapper(Arc::clone(&store)));
            let activity = ActivityStore::new(kv.clone());
            let mut last_hold = LastHold::default();
            let mut pending = None;
            let uid = UserSpliceId(701);

            let store_for_splice = Arc::clone(&store);
            let err1 = drive_with_state(
                &kv,
                &activity,
                config(),
                due_snapshot(),
                &mut last_hold,
                &mut pending,
                || Ok(uid),
                move |_, _, _, _, _| {
                    store_for_splice.fail_read.store(true, Ordering::SeqCst);
                    async { Ok(Err(NodeError::SpliceContributionMismatch)) }
                },
            )
            .await
            .unwrap_err();
            assert!(matches!(err1, SpliceInError::Kv(KvError::Io { .. })));
            assert!(pending.is_some());
            assert!(matches!(
                kv.read_splice_in(uid).await.unwrap(),
                Some(SpliceInRecord {
                    state: SpliceInRecordState::Negotiating,
                    ..
                })
            ));

            // Fail remove before delete on the second attempt; pending cleanup must stay armed.
            store.fail_remove_before.store(true, Ordering::SeqCst);
            let err2 = drive_with_state(
                &kv,
                &activity,
                config(),
                due_snapshot(),
                &mut last_hold,
                &mut pending,
                || unreachable!("retry finishes pending refusal before allocating a new id"),
                |_, _, _, _, _| async {
                    unreachable!("retry finishes pending refusal without starting a new splice")
                },
            )
            .await
            .unwrap_err();
            assert!(matches!(err2, SpliceInError::Kv(KvError::Io { .. })));
            assert!(pending.is_some());
            assert!(kv.read_splice_in(uid).await.unwrap().is_some());

            // Retry with store healthy: removes Negotiating, emits ContributionMismatch, clears Busy.
            let ev = drive_with_state(
                &kv,
                &activity,
                config(),
                due_snapshot(),
                &mut last_hold,
                &mut pending,
                || unreachable!("retry finishes pending refusal before allocating a new id"),
                |_, _, _, _, _| async {
                    unreachable!("retry finishes pending refusal without starting a new splice")
                },
            )
            .await
            .unwrap();
            assert_eq!(
                ev,
                Some(SpliceInEvent::Failed {
                    reason: SpliceInFailure::ContributionMismatch,
                })
            );
            assert!(pending.is_none());
            assert_eq!(kv.read_splice_in(uid).await.unwrap(), None);
            assert!(matches!(
                decide_on(&kv, config(), &due_snapshot(), &mut last_hold)
                    .await
                    .unwrap(),
                Decided::Start(_)
            ));

            // Case 2: FailAfter delete during refusal cleanup -> retry sees record gone and still
            // emits ContributionMismatch without stranding.
            let uid2 = UserSpliceId(702);
            let store_for_splice2 = Arc::clone(&store);
            let err3 = drive_with_state(
                &kv,
                &activity,
                config(),
                due_snapshot(),
                &mut last_hold,
                &mut pending,
                || Ok(uid2),
                move |_, _, _, _, _| {
                    store_for_splice2
                        .fail_remove_after
                        .store(true, Ordering::SeqCst);
                    async { Ok(Err(NodeError::SpliceContributionMismatch)) }
                },
            )
            .await
            .unwrap_err();
            assert!(matches!(err3, SpliceInError::Kv(KvError::Io { .. })));
            assert!(pending.is_some());
            assert_eq!(kv.read_splice_in(uid2).await.unwrap(), None);

            let ev2 = drive_with_state(
                &kv,
                &activity,
                config(),
                due_snapshot(),
                &mut last_hold,
                &mut pending,
                || unreachable!("retry finishes pending refusal before allocating a new id"),
                |_, _, _, _, _| async {
                    unreachable!("retry finishes pending refusal without starting a new splice")
                },
            )
            .await
            .unwrap();
            assert_eq!(
                ev2,
                Some(SpliceInEvent::Failed {
                    reason: SpliceInFailure::ContributionMismatch,
                })
            );
            assert!(pending.is_none());
        });
    }

    #[test]
    fn fault_fail_on_splice_in_batch_leaves_record_intact_and_retries_cleanly() {
        let uid = UserSpliceId(801);
        let plan = crate::faults::parse(&format!("write tender/activity/si_{:032x} 2 fail", uid.0))
            .unwrap();
        let kv = KvStore::from_store(
            crate::faults::FaultyStore::new(
                PaginatedKVStoreSyncWrapper(Arc::new(crate::kv::Memory::default())),
                plan,
                None,
            )
            .unwrap(),
        );
        let activity = ActivityStore::new(kv.clone());
        let record = SpliceInRecord {
            user_splice_id: uid,
            rate: FeeRate::from_sat_per_kwu(500),
            contribution: Some(RecordedContribution {
                added: Sat(49_500),
                fee: Sat(500),
            }),
            state: SpliceInRecordState::Signed {
                candidates: vec![SpliceInCandidate {
                    txid: txid(0x81),
                    contribution: None,
                }],
            },
        };
        block_on(async {
            kv.write_splice_in(&record).await.unwrap();
            activity::record_splice_in_signed(
                &activity,
                uid,
                record.contribution,
                txid(0x81),
                Some(OnchainTxStatus::Unconfirmed),
                None,
                100,
                SpliceInRowUpdate::UpsertUnfinalized,
                10,
            )
            .await
            .unwrap();

            // Fault::Fail on the atomic batch leaves splice_ins/<id> intact for replay.
            let err = on_channel_ready_with(
                &kv,
                &activity,
                Some(txid(0x81)),
                Some(OnchainTxStatus::Confirmed {
                    block_hash: BlockHash::all_zeros(),
                    confirmations: 7,
                    height: 100,
                }),
                None,
                106,
            )
            .await
            .unwrap_err();
            assert!(matches!(err, SpliceInStoreError::Kv(KvError::Io { .. })));
            assert_eq!(kv.read_splice_in(uid).await.unwrap(), Some(record));

            // Retry commits cleanly and emits Confirmed once.
            let events = on_channel_ready_with(
                &kv,
                &activity,
                Some(txid(0x81)),
                Some(OnchainTxStatus::Confirmed {
                    block_hash: BlockHash::all_zeros(),
                    confirmations: 7,
                    height: 100,
                }),
                None,
                106,
            )
            .await
            .unwrap();
            assert_eq!(events, vec![SpliceInEvent::Confirmed { txid: txid(0x81) }]);
            assert_eq!(kv.read_splice_in(uid).await.unwrap(), None);
        });
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "verifies FailAfter preserves both ChannelReady Confirmed and SpliceDiscarded Failed on retry"
    )]
    fn fault_fail_after_preserves_confirmed_and_failed_events_on_retry() {
        // Part A: ChannelReady removal hits FailAfter -> record removed on disk, Err returned,
        // out_events empty, and retry emits Confirmed once.
        let uid_ready = UserSpliceId(802);
        let plan_a = crate::faults::parse(&format!(
            "remove tender/splice_ins/{:032x} 1 fail-after",
            uid_ready.0
        ))
        .unwrap();
        let kv_a = KvStore::from_store(
            crate::faults::FaultyStore::new(
                PaginatedKVStoreSyncWrapper(Arc::new(crate::kv::Memory::default())),
                plan_a,
                None,
            )
            .unwrap(),
        );
        let activity_a = ActivityStore::new(kv_a.clone());
        let record_a = SpliceInRecord {
            user_splice_id: uid_ready,
            rate: FeeRate::from_sat_per_kwu(500),
            contribution: Some(RecordedContribution {
                added: Sat(49_500),
                fee: Sat(500),
            }),
            state: SpliceInRecordState::Signed {
                candidates: vec![SpliceInCandidate {
                    txid: txid(0x82),
                    contribution: None,
                }],
            },
        };
        block_on(async {
            kv_a.write_splice_in(&record_a).await.unwrap();
            activity::record_splice_in_signed(
                &activity_a,
                uid_ready,
                record_a.contribution,
                txid(0x82),
                Some(OnchainTxStatus::Unconfirmed),
                None,
                100,
                SpliceInRowUpdate::UpsertUnfinalized,
                10,
            )
            .await
            .unwrap();

            let mut out_events = Vec::new();
            {
                let _guard = kv_a.splice_in_lock.lock().await;
                let err = on_channel_ready_locked(
                    &kv_a,
                    &activity_a,
                    Some(txid(0x82)),
                    |_| {
                        (
                            Some(OnchainTxStatus::Confirmed {
                                block_hash: BlockHash::all_zeros(),
                                confirmations: 7,
                                height: 100,
                            }),
                            None,
                            106,
                        )
                    },
                    &mut out_events,
                )
                .await
                .unwrap_err();
                assert!(matches!(err, SpliceInStoreError::Kv(KvError::Io { .. })));
            }
            assert_eq!(out_events, []);
            assert_eq!(kv_a.read_splice_in(uid_ready).await.unwrap(), None);

            // Retry observes record already removed on disk and emits Confirmed once.
            let retry_events = on_channel_ready_with(
                &kv_a,
                &activity_a,
                Some(txid(0x82)),
                Some(OnchainTxStatus::Confirmed {
                    block_hash: BlockHash::all_zeros(),
                    confirmations: 7,
                    height: 100,
                }),
                None,
                106,
            )
            .await
            .unwrap();
            assert_eq!(
                retry_events,
                vec![SpliceInEvent::Confirmed { txid: txid(0x82) }]
            );
            // Subsequent call emits nothing.
            let second_events =
                on_channel_ready_with(&kv_a, &activity_a, Some(txid(0x82)), None, None, 106)
                    .await
                    .unwrap();
            assert_eq!(second_events, []);
        });

        // Part B: SpliceDiscarded removal hits FailAfter -> record removed on disk, Err returned,
        // out_events empty, and retry emits Failed once.
        let uid_disc = UserSpliceId(803);
        let plan_b = crate::faults::parse(&format!(
            "remove tender/splice_ins/{:032x} 1 fail-after",
            uid_disc.0
        ))
        .unwrap();
        let kv_b = KvStore::from_store(
            crate::faults::FaultyStore::new(
                PaginatedKVStoreSyncWrapper(Arc::new(crate::kv::Memory::default())),
                plan_b,
                None,
            )
            .unwrap(),
        );
        let activity_b = ActivityStore::new(kv_b.clone());
        let record_b = SpliceInRecord {
            user_splice_id: uid_disc,
            rate: FeeRate::from_sat_per_kwu(500),
            contribution: Some(RecordedContribution {
                added: Sat(49_500),
                fee: Sat(500),
            }),
            state: SpliceInRecordState::Signed {
                candidates: vec![SpliceInCandidate {
                    txid: txid(0x83),
                    contribution: None,
                }],
            },
        };
        block_on(async {
            kv_b.write_splice_in(&record_b).await.unwrap();
            let mut out_events = Vec::new();
            {
                let _guard = kv_b.splice_in_lock.lock().await;
                let err = on_splice_discarded_locked(
                    &kv_b,
                    &activity_b,
                    Some(uid_disc),
                    Some(txid(0x83)),
                    SpliceDiscardReason::Abandoned,
                    |_| SignedViews::default(),
                    &mut out_events,
                )
                .await
                .unwrap_err();
                assert!(matches!(err, SpliceInStoreError::Kv(KvError::Io { .. })));
            }
            assert_eq!(out_events, []);
            assert_eq!(kv_b.read_splice_in(uid_disc).await.unwrap(), None);

            let retry_events = on_splice_discarded_with(
                &kv_b,
                &activity_b,
                Some(uid_disc),
                Some(txid(0x83)),
                SpliceDiscardReason::Abandoned,
                100,
                |_| SignedTxView::unseen(),
            )
            .await
            .unwrap();
            assert_eq!(
                retry_events,
                vec![SpliceInEvent::Failed {
                    reason: SpliceInFailure::Abandoned,
                }]
            );
        });
    }

    #[test]
    fn fault_fail_after_preserves_txid_only_discard_failed_event_on_retry() {
        let uid = UserSpliceId(804);
        let plan = crate::faults::parse(&format!(
            "remove tender/splice_ins/{:032x} 1 fail-after",
            uid.0
        ))
        .unwrap();
        let kv = KvStore::from_store(
            crate::faults::FaultyStore::new(
                PaginatedKVStoreSyncWrapper(Arc::new(crate::kv::Memory::default())),
                plan,
                None,
            )
            .unwrap(),
        );
        let activity = ActivityStore::new(kv.clone());
        let record = SpliceInRecord {
            user_splice_id: uid,
            rate: FeeRate::from_sat_per_kwu(500),
            contribution: Some(RecordedContribution {
                added: Sat(49_500),
                fee: Sat(500),
            }),
            state: SpliceInRecordState::Signed {
                candidates: vec![SpliceInCandidate {
                    txid: txid(0x84),
                    contribution: None,
                }],
            },
        };
        block_on(async {
            kv.write_splice_in(&record).await.unwrap();
            let mut out_events = Vec::new();
            {
                let _guard = kv.splice_in_lock.lock().await;
                let err = on_splice_discarded_locked(
                    &kv,
                    &activity,
                    None,
                    Some(txid(0x84)),
                    SpliceDiscardReason::Abandoned,
                    |_| SignedViews::default(),
                    &mut out_events,
                )
                .await
                .unwrap_err();
                assert!(matches!(err, SpliceInStoreError::Kv(KvError::Io { .. })));
            }
            assert_eq!(out_events, []);
            assert_eq!(kv.read_splice_in(uid).await.unwrap(), None);

            let retry_events = on_splice_discarded_with(
                &kv,
                &activity,
                None,
                Some(txid(0x84)),
                SpliceDiscardReason::Abandoned,
                100,
                |_| SignedTxView::unseen(),
            )
            .await
            .unwrap();
            assert_eq!(
                retry_events,
                vec![SpliceInEvent::Failed {
                    reason: SpliceInFailure::Abandoned,
                }]
            );

            let second_events = on_splice_discarded_with(
                &kv,
                &activity,
                None,
                Some(txid(0x84)),
                SpliceDiscardReason::Abandoned,
                100,
                |_| SignedTxView::unseen(),
            )
            .await
            .unwrap();
            assert_eq!(second_events, []);
        });
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "verifies reconcile_signed FailAfter recovery for both Confirmed and Conflicted"
    )]
    fn fault_fail_after_preserves_reconcile_signed_confirmed_and_conflicted_events_on_retry() {
        // Part A: Confirmed (Locked) removal hits FailAfter -> retry emits Confirmed once.
        let uid_locked = UserSpliceId(805);
        let plan_a = crate::faults::parse(&format!(
            "remove tender/splice_ins/{:032x} 1 fail-after",
            uid_locked.0
        ))
        .unwrap();
        let kv_a = KvStore::from_store(
            crate::faults::FaultyStore::new(
                PaginatedKVStoreSyncWrapper(Arc::new(crate::kv::Memory::default())),
                plan_a,
                None,
            )
            .unwrap(),
        );
        let activity_a = ActivityStore::new(kv_a.clone());
        let record_a = SpliceInRecord {
            user_splice_id: uid_locked,
            rate: FeeRate::from_sat_per_kwu(500),
            contribution: Some(RecordedContribution {
                added: Sat(49_500),
                fee: Sat(500),
            }),
            state: SpliceInRecordState::Signed {
                candidates: vec![SpliceInCandidate {
                    txid: txid(0x85),
                    contribution: None,
                }],
            },
        };
        block_on(async {
            kv_a.write_splice_in(&record_a).await.unwrap();
            activity::record_splice_in_signed(
                &activity_a,
                uid_locked,
                record_a.contribution,
                txid(0x85),
                Some(OnchainTxStatus::Unconfirmed),
                None,
                100,
                SpliceInRowUpdate::UpsertUnfinalized,
                10,
            )
            .await
            .unwrap();

            let mut out_events = Vec::new();
            let err = reconcile_signed_with_views_into(
                &kv_a,
                &activity_a,
                |_| SignedViews {
                    best_height: 106,
                    views: vec![(
                        txid(0x85),
                        SignedTxView {
                            delta: None,
                            outcome: SignedOutcome::Locked,
                            status: Some(OnchainTxStatus::Confirmed {
                                block_hash: BlockHash::all_zeros(),
                                confirmations: 7,
                                height: 100,
                            }),
                        },
                    )],
                },
                &mut out_events,
            )
            .await
            .unwrap_err();
            assert!(matches!(err, SpliceInStoreError::Kv(KvError::Io { .. })));
            assert_eq!(out_events, []);
            assert_eq!(kv_a.read_splice_in(uid_locked).await.unwrap(), None);

            let mut retry_events = Vec::new();
            reconcile_signed_with_views_into(
                &kv_a,
                &activity_a,
                |_| SignedViews::default(),
                &mut retry_events,
            )
            .await
            .unwrap();
            assert_eq!(
                retry_events,
                vec![SpliceInEvent::Confirmed { txid: txid(0x85) }]
            );

            let mut second_events = Vec::new();
            reconcile_signed_with_views_into(
                &kv_a,
                &activity_a,
                |_| SignedViews::default(),
                &mut second_events,
            )
            .await
            .unwrap();
            assert_eq!(second_events, []);
        });

        // Part B: Conflicted removal hits FailAfter -> retry emits Failed(Conflicted) once.
        let uid_conflicted = UserSpliceId(806);
        let plan_b = crate::faults::parse(&format!(
            "remove tender/splice_ins/{:032x} 1 fail-after",
            uid_conflicted.0
        ))
        .unwrap();
        let kv_b = KvStore::from_store(
            crate::faults::FaultyStore::new(
                PaginatedKVStoreSyncWrapper(Arc::new(crate::kv::Memory::default())),
                plan_b,
                None,
            )
            .unwrap(),
        );
        let activity_b = ActivityStore::new(kv_b.clone());
        let record_b = SpliceInRecord {
            user_splice_id: uid_conflicted,
            rate: FeeRate::from_sat_per_kwu(500),
            contribution: Some(RecordedContribution {
                added: Sat(49_500),
                fee: Sat(500),
            }),
            state: SpliceInRecordState::Signed {
                candidates: vec![SpliceInCandidate {
                    txid: txid(0x86),
                    contribution: None,
                }],
            },
        };
        block_on(async {
            kv_b.write_splice_in(&record_b).await.unwrap();
            activity::record_splice_in_signed(
                &activity_b,
                uid_conflicted,
                record_b.contribution,
                txid(0x86),
                Some(OnchainTxStatus::Unconfirmed),
                None,
                100,
                SpliceInRowUpdate::UpsertUnfinalized,
                10,
            )
            .await
            .unwrap();

            let mut out_events = Vec::new();
            let err = reconcile_signed_with_views_into(
                &kv_b,
                &activity_b,
                |_| SignedViews {
                    best_height: 106,
                    views: vec![(
                        txid(0x86),
                        SignedTxView {
                            delta: None,
                            outcome: SignedOutcome::Conflicted,
                            status: Some(OnchainTxStatus::Conflicted {
                                by: txid(0x99),
                                height: 100,
                            }),
                        },
                    )],
                },
                &mut out_events,
            )
            .await
            .unwrap_err();
            assert!(matches!(err, SpliceInStoreError::Kv(KvError::Io { .. })));
            assert_eq!(out_events, []);
            assert_eq!(kv_b.read_splice_in(uid_conflicted).await.unwrap(), None);

            let mut retry_events = Vec::new();
            reconcile_signed_with_views_into(
                &kv_b,
                &activity_b,
                |_| SignedViews::default(),
                &mut retry_events,
            )
            .await
            .unwrap();
            assert_eq!(
                retry_events,
                vec![SpliceInEvent::Failed {
                    reason: SpliceInFailure::Conflicted,
                }]
            );

            let mut second_events = Vec::new();
            reconcile_signed_with_views_into(
                &kv_b,
                &activity_b,
                |_| SignedViews::default(),
                &mut second_events,
            )
            .await
            .unwrap();
            assert_eq!(second_events, []);
        });
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "verifies drive_with_activity signed backfill on finalized row, CommitExtraOpsOnly read failure, and RecordLookup::Missing"
    )]
    fn drive_with_activity_batches_signed_backfill_under_commit_extra_ops_only_and_preserves_missing()
     {
        struct FailActivityReads {
            fail: Arc<std::sync::atomic::AtomicBool>,
            inner: Arc<crate::kv::Memory>,
        }
        impl tender_ldk_engine::lightning::util::persist::KVStoreSync for FailActivityReads {
            fn read(&self, p: &str, s: &str, k: &str) -> io::Result<Vec<u8>> {
                if s == ACTIVITY_SECONDARY && self.fail.load(std::sync::atomic::Ordering::SeqCst) {
                    return Err(io::Error::new(io::ErrorKind::Other, "activity read failed"));
                }
                self.inner.read(p, s, k)
            }
            fn write(&self, p: &str, s: &str, k: &str, buf: Vec<u8>) -> io::Result<()> {
                self.inner.write(p, s, k, buf)
            }
            fn remove(&self, p: &str, s: &str, k: &str, lazy: bool) -> io::Result<()> {
                self.inner.remove(p, s, k, lazy)
            }
            fn list(&self, p: &str, s: &str) -> io::Result<Vec<String>> {
                self.inner.list(p, s)
            }
        }
        impl tender_ldk_engine::lightning::util::persist::PaginatedKVStoreSync for FailActivityReads {
            fn list_paginated(
                &self,
                p: &str,
                s: &str,
                tok: Option<tender_ldk_engine::lightning::util::persist::PageToken>,
            ) -> io::Result<tender_ldk_engine::lightning::util::persist::PaginatedListResponse>
            {
                self.inner.list_paginated(p, s, tok)
            }
        }
        impl tender_ldk_engine::io::BatchKVStoreSync for FailActivityReads {
            fn write_batch(&self, ops: Vec<tender_ldk_engine::io::BatchOp>) -> io::Result<()> {
                self.inner.write_batch(ops)
            }
        }

        // Case 1: Found(Signed) with finalized si_<id> (added == 0) backfills finalized row
        // atomically with live.contribution.
        let kv1 = KvStore::in_memory();
        let activity1 = ActivityStore::new(kv1.clone());
        let mut last_hold1 = LastHold::default();
        let uid1 = UserSpliceId(810);
        let contrib1 = SpliceContribution {
            parameters: SpliceParameters::In {
                amount_sats: 49_500,
            },
            estimated_fee_sats: 500,
            feerate_sat_per_kwu: 500,
            user_splice_id: Some(uid1),
        };
        block_on(async {
            let kv_cb = kv1.clone();
            let act_cb = activity1.clone();
            drive_with_activity(
                &kv1,
                &activity1,
                config(),
                due_snapshot(),
                &mut last_hold1,
                || Ok(uid1),
                move |_, _, _, _, id| async move {
                    // Simulate SpliceNegotiated + finalized confirmation arriving before drive returns.
                    let _ = on_splice_negotiated_with(
                        &kv_cb,
                        &act_cb,
                        Some(id),
                        txid(0x91),
                        Some(OnchainTxStatus::Confirmed {
                            block_hash: BlockHash::all_zeros(),
                            confirmations: 7,
                            height: 100,
                        }),
                        None,
                        106,
                        |_| None,
                    )
                    .await
                    .unwrap();
                    // Mark si_<id> finalized with added = 0 (confirmed before contribution arrived).
                    activity::record_splice_in_signed(
                        &act_cb,
                        id,
                        None,
                        txid(0x91),
                        Some(OnchainTxStatus::Confirmed {
                            block_hash: BlockHash::all_zeros(),
                            confirmations: 7,
                            height: 100,
                        }),
                        None,
                        106,
                        SpliceInRowUpdate::UpdateExisting(SpliceInFinalizePolicy::ConfirmedOnly),
                        20,
                    )
                    .await
                    .unwrap();
                    assert!(
                        act_cb
                            .read_entry(ActivityId::SpliceIn(tender_core::activity::UserSpliceId(
                                id.0
                            )))
                            .await
                            .unwrap()
                            .unwrap()
                            .finalized
                    );
                    Ok(Ok(contrib1))
                },
            )
            .await
            .unwrap();

            let stored = kv1.read_splice_in(uid1).await.unwrap().unwrap();
            assert_eq!(
                stored.contribution,
                Some(RecordedContribution {
                    added: Sat(49_500),
                    fee: Sat(500),
                })
            );
            let entry = activity1
                .read_entry(ActivityId::SpliceIn(tender_core::activity::UserSpliceId(
                    uid1.0,
                )))
                .await
                .unwrap()
                .unwrap();
            assert!(entry.finalized);
            assert_eq!(
                entry.kind,
                ActivityKind::SpliceIn {
                    added: Msat(49_500_000),
                    confirmations: 7,
                    fee: Msat(500_000),
                    status: SpliceInActivityStatus::Confirmed,
                    txid: Some(txid(0x91)),
                    user_splice_id: tender_core::activity::UserSpliceId(uid1.0),
                }
            );
        });

        // Case 2: Found(Signed) when activity pre-commit read fails -> CommitExtraOpsOnly
        // still commits live.contribution into tender/splice_ins/<id>.
        let fail = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let kv2 = KvStore::from_store(PaginatedKVStoreSyncWrapper(Arc::new(FailActivityReads {
            fail: Arc::clone(&fail),
            inner: Arc::new(crate::kv::Memory::default()),
        })));
        let activity2 = ActivityStore::new(kv2.clone());
        let mut last_hold2 = LastHold::default();
        let uid2 = UserSpliceId(811);
        let contrib2 = SpliceContribution {
            parameters: SpliceParameters::In {
                amount_sats: 49_400,
            },
            estimated_fee_sats: 600,
            feerate_sat_per_kwu: 500,
            user_splice_id: Some(uid2),
        };
        block_on(async {
            let kv_cb = kv2.clone();
            let act_cb = activity2.clone();
            let fail_cb = Arc::clone(&fail);
            drive_with_activity(
                &kv2,
                &activity2,
                config(),
                due_snapshot(),
                &mut last_hold2,
                || Ok(uid2),
                move |_, _, _, _, id| async move {
                    let _ = on_splice_negotiated_with(
                        &kv_cb,
                        &act_cb,
                        Some(id),
                        txid(0x92),
                        None,
                        None,
                        100,
                        |_| None,
                    )
                    .await
                    .unwrap();
                    fail_cb.store(true, std::sync::atomic::Ordering::SeqCst);
                    Ok(Ok(contrib2))
                },
            )
            .await
            .unwrap();

            let stored = kv2.read_splice_in(uid2).await.unwrap().unwrap();
            assert_eq!(
                stored.contribution,
                Some(RecordedContribution {
                    added: Sat(49_400),
                    fee: Sat(600),
                })
            );
        });

        // Case 3: RecordLookup::Missing backfills si_<id> without recreating tender/splice_ins/<id>.
        let kv3 = KvStore::in_memory();
        let activity3 = ActivityStore::new(kv3.clone());
        let mut last_hold3 = LastHold::default();
        let uid3 = UserSpliceId(812);
        let contrib3 = SpliceContribution {
            parameters: SpliceParameters::In {
                amount_sats: 49_300,
            },
            estimated_fee_sats: 700,
            feerate_sat_per_kwu: 500,
            user_splice_id: Some(uid3),
        };
        block_on(async {
            let kv_cb = kv3.clone();
            let act_cb = activity3.clone();
            drive_with_activity(
                &kv3,
                &activity3,
                config(),
                due_snapshot(),
                &mut last_hold3,
                || Ok(uid3),
                move |_, _, _, _, id| async move {
                    let _ = on_splice_negotiation_failed_with(
                        &kv_cb,
                        &act_cb,
                        Some(id),
                        Some(&SpliceFailureReason::PeerDisconnected),
                    )
                    .await
                    .unwrap();
                    Ok(Ok(contrib3))
                },
            )
            .await
            .unwrap();

            assert_eq!(kv3.read_splice_in(uid3).await.unwrap(), None);
            let entry = activity3
                .read_entry(ActivityId::SpliceIn(tender_core::activity::UserSpliceId(
                    uid3.0,
                )))
                .await
                .unwrap()
                .unwrap();
            assert!(entry.finalized);
            assert_eq!(
                entry.kind,
                ActivityKind::SpliceIn {
                    added: Msat(49_300_000),
                    confirmations: 0,
                    fee: Msat(700_000),
                    status: SpliceInActivityStatus::Failed,
                    txid: None,
                    user_splice_id: tender_core::activity::UserSpliceId(uid3.0),
                }
            );
        });
    }
}
