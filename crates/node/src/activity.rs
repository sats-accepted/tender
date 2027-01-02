//! Spec 03, The activity feed, and spec 04, Key layout and schema versioning: event hooks,
//! channel-close tx attachment, live read joins, and settled-snapshot reconciliation.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use tender_core::activity::{
    ActivityCursor, ActivityEntry, ActivityId, ActivityKind, ActivityPage, BatchSweepInput,
    CloseActivityStatus, ClosingType, FINALIZATION_DEPTH, LnSendActivityStatus,
    OnchainActivityStatus, OnchainSendActivityStatus, OnchainSendId, PendingCandidate, SendFailure,
    SignedMsat, SpliceInActivityStatus, UserSpliceId, anchor_bump_fee,
    direct_send_returned_to_wallet, is_blocking_pending_part, splice_out_returned_to_wallet,
    split_batch_sweep_fee,
};
use tender_core::amount::{Msat, Sat};
use tender_core::onchain_send::SignedState;
use tender_ldk_engine::bitcoin::hashes::Hash as _;
use tender_ldk_engine::bitcoin::{OutPoint, Txid};
use tender_ldk_engine::io::BatchOp;
use tender_ldk_engine::lightning::chain::channelmonitor::BalanceSource;
use tender_ldk_engine::lightning::events::{ClosureReason, PaymentFailureReason};
use tender_ldk_engine::lightning::ln::channelmanager::PaymentId;
use tender_ldk_engine::lightning::ln::types::ChannelId;
use tender_ldk_engine::lightning_types::payment::PaymentHash;
use tender_ldk_engine::payment::{
    ConfirmationStatus, FailureProvenance, OnchainTxStatus, PaymentDetails, PaymentDirection,
    PaymentKind, PaymentRecord, PaymentStatus, TransactionType, UnspentOutput,
};
use tender_ldk_engine::{
    BalanceDetails, ChannelDetails, Event, LightningBalance, Node, NodeError, OnchainSyncedTx,
    PendingSweepBalance, SpliceDiscardReason, UserSpliceId as LdkUserSpliceId, WalletTxDelta,
};
use tokio::runtime::Handle;
use tokio::task::JoinError;

use crate::Wallet;
use crate::activity_store::{
    ActivityPageEntry, ActivityPageError, ActivityStore, ActivityStoreError, AttachedCloseTx,
    ChannelCloseTxs, ModifyBatchError, ModifyOutcome, PreCommitActivityFailure, PreCommitPolicy,
    SettledReconcileResult, SettledReconcileSnapshot,
};
use crate::balance::ReconcileBalanceSnapshot;
use crate::kv::{KvError, KvStore, RecordedContribution, SpliceInRecordState};
use crate::onchain_sends::{
    AttemptKind, OnchainSend, OnchainSendState, Recorded, SendQuery, SendView, SettleError,
    send_view_on_node,
};
use crate::splice_in::reported_candidate;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum TxStatusFetch {
    Known(Option<OnchainTxStatus>),
    NotFetched,
}

/// Read-only node queries used by activity event hooks and live read joins.
pub(crate) trait ActivitySource {
    fn best_block_height(&self) -> u32;
    fn is_claim_committed(
        &self,
        payment_hash: PaymentHash,
        claim_id: PaymentId,
    ) -> Result<bool, NodeError>;
    fn list_balances(&self) -> BalanceDetails;
    fn list_channels(&self) -> Vec<ChannelDetails>;
    fn list_unspent(&self) -> Vec<UnspentOutput>;
    fn onchain_tx_record(
        &self,
        payment_id: &PaymentId,
    ) -> Result<Option<PaymentDetails>, NodeError>;
    fn payment_record(&self, payment_id: &PaymentId) -> Result<Option<PaymentRecord>, NodeError>;
    fn tx_status(&self, txid: &Txid) -> Option<OnchainTxStatus>;
    fn tx_status_fetch(&self, txid: &Txid) -> TxStatusFetch {
        TxStatusFetch::Known(self.tx_status(txid))
    }
    fn tx_wallet_delta(&self, txid: &Txid) -> Option<WalletTxDelta>;
}

impl ActivitySource for Node {
    fn best_block_height(&self) -> u32 {
        self.onchain_payment().best_block_height()
    }

    fn is_claim_committed(
        &self,
        payment_hash: PaymentHash,
        claim_id: PaymentId,
    ) -> Result<bool, NodeError> {
        self.is_claim_committed(payment_hash, claim_id)
    }

    fn list_balances(&self) -> BalanceDetails {
        self.list_balances()
    }

    fn list_channels(&self) -> Vec<ChannelDetails> {
        self.list_channels()
    }

    fn list_unspent(&self) -> Vec<UnspentOutput> {
        self.onchain_payment().list_unspent()
    }

    fn onchain_tx_record(
        &self,
        payment_id: &PaymentId,
    ) -> Result<Option<PaymentDetails>, NodeError> {
        self.onchain_tx_record(payment_id)
    }

    fn payment_record(&self, payment_id: &PaymentId) -> Result<Option<PaymentRecord>, NodeError> {
        self.payment_record(payment_id)
    }

    fn tx_status(&self, txid: &Txid) -> Option<OnchainTxStatus> {
        self.onchain_payment().tx_status(txid)
    }

    fn tx_wallet_delta(&self, txid: &Txid) -> Option<WalletTxDelta> {
        self.onchain_payment().tx_wallet_delta(txid)
    }
}

/// Errors from activity event hooks that must stop replay or the event loop before ack.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ActivityHookError {
    #[error("reading node state for activity entry")]
    Node(#[source] NodeError),
    #[error(transparent)]
    Store(#[from] ActivityStoreError),
}

pub(crate) fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

fn onchain_status_and_depth(
    tx_status: Option<&OnchainTxStatus>,
    best_height: u32,
) -> (OnchainActivityStatus, u32, bool) {
    match tx_status {
        Some(OnchainTxStatus::Confirmed { confirmations, .. }) => (
            OnchainActivityStatus::Confirmed,
            *confirmations,
            *confirmations >= FINALIZATION_DEPTH,
        ),
        Some(OnchainTxStatus::Conflicted { height, .. }) => {
            let depth = best_height.saturating_add(1).saturating_sub(*height);
            (
                OnchainActivityStatus::Conflicted,
                depth,
                depth >= FINALIZATION_DEPTH,
            )
        }
        Some(OnchainTxStatus::Unconfirmed) | None => (OnchainActivityStatus::Unconfirmed, 0, false),
    }
}

fn skimmed_fee_msat(record: &PaymentRecord) -> Msat {
    let fee = match &record.details.kind {
        PaymentKind::Bolt11 {
            counterparty_skimmed_fee_msat,
            ..
        }
        | PaymentKind::Bolt12Offer {
            counterparty_skimmed_fee_msat,
            ..
        } => *counterparty_skimmed_fee_msat,
        PaymentKind::Bolt12Refund { .. }
        | PaymentKind::Onchain { .. }
        | PaymentKind::Spontaneous { .. } => None,
    };
    Msat(fee.unwrap_or(0))
}

fn read_payment_record_lenient(
    source: &impl ActivitySource,
    payment_id: &PaymentId,
) -> Result<PaymentRecordLookup, NodeError> {
    match source.payment_record(payment_id) {
        Ok(Some(record)) => Ok(PaymentRecordLookup::Found(Box::new(record))),
        Ok(None) => Ok(PaymentRecordLookup::Missing),
        Err(NodeError::CorruptPaymentRecord) => {
            log::warn!("passing over corrupt payment record {payment_id} for activity feed");
            Ok(PaymentRecordLookup::Corrupt)
        }
        Err(err) => Err(err),
    }
}

enum PaymentRecordLookup {
    Corrupt,
    Found(Box<PaymentRecord>),
    Missing,
}

fn classify_closure(reason: Option<&ClosureReason>, is_funded: bool) -> ClosingType {
    match reason {
        Some(
            ClosureReason::CommitmentTxConfirmed | ClosureReason::CounterpartyForceClosed { .. },
        ) => ClosingType::RemoteForce,
        Some(
            ClosureReason::CounterpartyCoopClosedUnfundedChannel
            | ClosureReason::DisconnectedPeer
            | ClosureReason::FundingBatchClosure
            | ClosureReason::FundingTimedOut
            | ClosureReason::LocallyCoopClosedUnfundedChannel
            | ClosureReason::OutdatedChannelManager,
        )
        | None => ClosingType::Other,
        Some(
            ClosureReason::CounterpartyInitiatedCooperativeClosure
            | ClosureReason::LegacyCooperativeClosure
            | ClosureReason::LocallyInitiatedCooperativeClosure,
        ) => ClosingType::Cooperative {
            channel_balance: None,
        },
        Some(
            ClosureReason::HTLCsTimedOut { .. }
            | ClosureReason::HolderForceClosed { .. }
            | ClosureReason::PeerFeerateTooLow { .. },
        ) => ClosingType::LocalForce,
        Some(ClosureReason::ProcessingError { .. }) => {
            if is_funded {
                ClosingType::LocalForce
            } else {
                ClosingType::Other
            }
        }
    }
}

fn closure_type_with_balance(
    reason: Option<&ClosureReason>,
    last_local_balance_msat: Option<u64>,
    is_funded: bool,
    has_revoked_output: bool,
) -> ClosingType {
    if has_revoked_output {
        return ClosingType::Revoked;
    }
    match reason {
        Some(
            ClosureReason::CounterpartyInitiatedCooperativeClosure
            | ClosureReason::LocallyInitiatedCooperativeClosure,
        ) => ClosingType::Cooperative {
            channel_balance: last_local_balance_msat.map(Msat),
        },
        _ => classify_closure(reason, is_funded),
    }
}

fn merge_closing_type(
    existing: Option<ClosingType>,
    incoming: ClosingType,
    has_revoked_output: bool,
) -> ClosingType {
    if has_revoked_output {
        return ClosingType::Revoked;
    }
    match (existing, incoming) {
        (
            Some(ClosingType::Cooperative {
                channel_balance: Some(prev),
            }),
            ClosingType::Cooperative {
                channel_balance: None,
            },
        ) => ClosingType::Cooperative {
            channel_balance: Some(prev),
        },
        (Some(prev), ClosingType::Other) if prev != ClosingType::Other => prev,
        _ => incoming,
    }
}

fn has_revoked_balance(balances: &BalanceDetails, channel_id: ChannelId) -> bool {
    balances.lightning_balances.iter().any(|balance| {
        matches!(
            balance,
            LightningBalance::CounterpartyRevokedOutputClaimable { channel_id: id, .. }
                if *id == channel_id
        )
    })
}

fn balance_channel_id(balance: &LightningBalance) -> ChannelId {
    match *balance {
        LightningBalance::ClaimableAwaitingConfirmations { channel_id, .. }
        | LightningBalance::ClaimableOnChannelClose { channel_id, .. }
        | LightningBalance::ContentiousClaimable { channel_id, .. }
        | LightningBalance::CounterpartyRevokedOutputClaimable { channel_id, .. }
        | LightningBalance::MaybePreimageClaimableHTLC { channel_id, .. }
        | LightningBalance::MaybeTimeoutClaimableHTLC { channel_id, .. } => channel_id,
    }
}

fn sweep_channel_id(sweep: &PendingSweepBalance) -> Option<ChannelId> {
    match *sweep {
        PendingSweepBalance::AwaitingThresholdConfirmations { channel_id, .. }
        | PendingSweepBalance::BroadcastAwaitingConfirmation { channel_id, .. }
        | PendingSweepBalance::PendingBroadcast { channel_id, .. } => channel_id,
    }
}

fn sweep_txid_and_amount(sweep: &PendingSweepBalance) -> Option<(Txid, u64)> {
    match *sweep {
        PendingSweepBalance::AwaitingThresholdConfirmations {
            latest_spending_txid,
            amount_satoshis,
            ..
        }
        | PendingSweepBalance::BroadcastAwaitingConfirmation {
            latest_spending_txid,
            amount_satoshis,
            ..
        } => Some((latest_spending_txid, amount_satoshis)),
        PendingSweepBalance::PendingBroadcast { .. } => None,
    }
}

/// The sweeper's inputs to batch sweep `txid`: those naming it, else all of `channels`' inputs,
/// only if they cover every channel and total `fee` plus `received`.
fn batch_sweep_inputs(
    sweeps: &[PendingSweepBalance],
    txid: Txid,
    channels: &[ChannelId],
    fee: Sat,
    received: Sat,
) -> Option<Vec<BatchSweepInput>> {
    let inputs: Vec<(Txid, BatchSweepInput)> = sweeps
        .iter()
        .filter_map(|sweep| {
            let channel_id = sweep_channel_id(sweep).filter(|id| channels.contains(id))?;
            let (spending_txid, amount_sats) = sweep_txid_and_amount(sweep)?;
            let amount = Sat(amount_sats);
            Some((spending_txid, BatchSweepInput { channel_id, amount }))
        })
        .collect();
    let accounts = |matched: &[BatchSweepInput]| {
        let total = matched
            .iter()
            .try_fold(0_u64, |sum, input| sum.checked_add(input.amount.0));
        total.and_then(|total| total.checked_sub(fee.0)) == Some(received.0)
            && channels
                .iter()
                .all(|channel| matched.iter().any(|input| input.channel_id == *channel))
    };
    let by_txid: Vec<BatchSweepInput> = inputs
        .iter()
        .filter(|(spending, _)| *spending == txid)
        .map(|(_, input)| *input)
        .collect();
    if accounts(&by_txid) {
        return Some(by_txid);
    }
    let all: Vec<BatchSweepInput> = inputs.iter().map(|(_, input)| *input).collect();
    accounts(&all).then_some(all)
}

fn channel_has_pending_balance(balances: &BalanceDetails, channel_id: ChannelId) -> bool {
    balances
        .lightning_balances
        .iter()
        .any(|balance| balance_channel_id(balance) == channel_id)
        || balances
            .pending_balances_from_channel_closures
            .iter()
            .any(|sweep| sweep_channel_id(sweep) == Some(channel_id))
}

fn channel_close_unlock_height(balances: &BalanceDetails, channel_id: ChannelId) -> Option<u32> {
    balances
        .lightning_balances
        .iter()
        .filter_map(|balance| match *balance {
            LightningBalance::ClaimableAwaitingConfirmations {
                channel_id: id,
                confirmation_height,
                source: BalanceSource::HolderForceClosed,
                ..
            } if id == channel_id => Some(confirmation_height),
            _ => None,
        })
        .max()
}

fn channel_close_is_settled(
    channel_id: ChannelId,
    channels: &[ChannelDetails],
    balances: &BalanceDetails,
    tx_status: impl Fn(&Txid) -> Option<OnchainTxStatus>,
) -> bool {
    if channels
        .iter()
        .any(|channel| channel.channel_id == channel_id)
    {
        return false;
    }
    if balances
        .lightning_balances
        .iter()
        .any(|balance| balance_channel_id(balance) == channel_id)
    {
        return false;
    }
    balances
        .pending_balances_from_channel_closures
        .iter()
        .filter(|sweep| sweep_channel_id(sweep) == Some(channel_id))
        .all(|sweep| match sweep_txid_and_amount(sweep) {
            None => false,
            Some((txid, _)) => matches!(tx_status(&txid), Some(OnchainTxStatus::Confirmed { .. })),
        })
}

fn recompute_close_totals(close_txs: &ChannelCloseTxs) -> (SignedMsat, Option<Msat>) {
    let claimed = close_txs.txs.values().fold(SignedMsat::ZERO, |sum, tx| {
        SignedMsat(sum.0.saturating_add(tx.claimed.0))
    });
    if close_txs.txs.is_empty() {
        return (claimed, None);
    }
    let all_coop = close_txs.txs.values().all(|tx| tx.is_coop_close);
    if all_coop {
        return (claimed, Some(Msat(0)));
    }
    let mut fee_sum = 0_u64;
    for tx in close_txs.txs.values() {
        if tx.is_coop_close {
            continue;
        }
        let Some(fee) = tx.fee else {
            return (claimed, None);
        };
        fee_sum = fee_sum.saturating_add(fee.0);
    }
    (claimed, Some(Msat(fee_sum)))
}

fn close_txs_all_deep(
    close_txs: &ChannelCloseTxs,
    tx_status: impl Fn(&Txid) -> Option<OnchainTxStatus>,
) -> bool {
    !close_txs.txs.is_empty()
        && close_txs.txs.keys().all(|txid| {
            matches!(
                tx_status(txid),
                Some(OnchainTxStatus::Confirmed { confirmations, .. })
                    if confirmations >= FINALIZATION_DEPTH
            )
        })
}

fn update_close_settled_height(close_txs: &mut ChannelCloseTxs, settled: bool, best_height: u32) {
    if !settled || !close_txs.txs.is_empty() || close_txs.close_txid.is_some() {
        close_txs.settled_at_height = None;
    } else if close_txs.settled_at_height.is_none() && best_height > 0 {
        close_txs.settled_at_height = Some(best_height);
    }
}

fn channel_close_finalized(
    settled: bool,
    closing_type: ClosingType,
    close_txs: &ChannelCloseTxs,
    best_height: u32,
    tx_status: impl Fn(&Txid) -> Option<OnchainTxStatus>,
) -> bool {
    if !settled {
        return false;
    }
    if !close_txs.txs.is_empty() {
        return close_txs_all_deep(close_txs, tx_status);
    }
    let zero_coop = closing_type.channel_balance() == Some(Msat(0));
    let close_tx_deep = close_txs.close_txid.is_some_and(|txid| {
        matches!(
            tx_status(&txid),
            Some(OnchainTxStatus::Confirmed { confirmations, .. })
                if confirmations >= FINALIZATION_DEPTH
        )
    });
    let no_payout_deep = close_txs.close_txid.is_none()
        && close_txs
            .settled_at_height
            .is_some_and(|height| best_height.saturating_sub(height) >= FINALIZATION_DEPTH);
    zero_coop || close_tx_deep || no_payout_deep
}

fn wallet_delta_claimed(delta: WalletTxDelta) -> SignedMsat {
    let received = i128::from(delta.received_sats).saturating_mul(1_000);
    let sent = i128::from(delta.sent_sats).saturating_mul(1_000);
    SignedMsat(received.saturating_sub(sent))
}

fn retain_confirmed_close_txs(
    close_txs: &mut ChannelCloseTxs,
    tx_status: impl Fn(&Txid) -> TxStatusFetch,
) {
    close_txs.txs.retain(|txid, _| {
        matches!(
            tx_status(txid),
            TxStatusFetch::NotFetched
                | TxStatusFetch::Known(Some(OnchainTxStatus::Confirmed { .. }))
        )
    });
    if close_txs.close_txid.is_some_and(|txid| {
        matches!(
            tx_status(&txid),
            TxStatusFetch::Known(
                None | Some(OnchainTxStatus::Conflicted { .. } | OnchainTxStatus::Unconfirmed)
            )
        )
    }) {
        close_txs.close_txid = None;
    }
}

pub(crate) async fn record_ln_receive(
    activity: &ActivityStore,
    payment_id: PaymentId,
    payment_hash: PaymentHash,
    amount_msat: u64,
    fee: Msat,
    finalized: bool,
    now_secs: u64,
) -> Result<(), ActivityStoreError> {
    let id = ActivityId::LnReceive(payment_id);
    let _ = activity
        .modify_entry(id, |existing| {
            let (created_at_secs, already_finalized) = existing
                .map_or((now_secs, false), |entry| {
                    (entry.created_at_secs, entry.finalized)
                });
            Some(ActivityEntry {
                created_at_secs,
                finalized: already_finalized || finalized,
                kind: ActivityKind::LnReceive {
                    amount: Msat(amount_msat),
                    fee,
                    payment_hash,
                    payment_id,
                },
            })
        })
        .await?;
    Ok(())
}

/// Flips an unfinalized `od_<payment_id>` row to `finalized: true` once its sync has committed
/// and the row is still confirmed or conflicted at or past [`FINALIZATION_DEPTH`].
pub(crate) async fn finalize_onchain_deposit(
    activity: &ActivityStore,
    payment_id: PaymentId,
) -> Result<(), ActivityStoreError> {
    let id = ActivityId::OnchainDeposit(payment_id);
    let _ = activity
        .modify_entry(id, |existing| {
            let mut entry = existing?;
            if entry.finalized {
                return None;
            }
            let ready = matches!(
                entry.kind,
                ActivityKind::OnchainDeposit {
                    confirmations,
                    status: OnchainActivityStatus::Confirmed | OnchainActivityStatus::Conflicted,
                    ..
                } if confirmations >= FINALIZATION_DEPTH
            );
            if !ready {
                return None;
            }
            entry.finalized = true;
            Some(entry)
        })
        .await?;
    Ok(())
}

/// Flips an unfinalized `ab_<txid>` row to `finalized: true` once its sync has committed and
/// the row is still confirmed or conflicted at or past [`FINALIZATION_DEPTH`].
pub(crate) async fn finalize_anchor_bump(
    activity: &ActivityStore,
    txid: Txid,
) -> Result<(), ActivityStoreError> {
    let id = ActivityId::AnchorBump(txid);
    let _ = activity
        .modify_entry(id, |existing| {
            let mut entry = existing?;
            if entry.finalized {
                return None;
            }
            let ready = matches!(
                entry.kind,
                ActivityKind::AnchorBump {
                    confirmations,
                    status: OnchainActivityStatus::Confirmed | OnchainActivityStatus::Conflicted,
                    ..
                } if confirmations >= FINALIZATION_DEPTH
            );
            if !ready {
                return None;
            }
            entry.finalized = true;
            Some(entry)
        })
        .await?;
    Ok(())
}

/// Outcome of attempting to finalize a `cc_<channel_id>` entry against committed engine state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ChannelCloseFinalization {
    Completed,
    Deferred,
}

async fn finalize_channel_close_using_statuses(
    activity: &ActivityStore,
    channel_id: ChannelId,
    channels: &[ChannelDetails],
    balances: &BalanceDetails,
    best_height: u32,
    status_map: &BTreeMap<Txid, Option<OnchainTxStatus>>,
) -> Result<(), ActivityStoreError> {
    let settled = channel_close_is_settled(channel_id, channels, balances, |txid| {
        status_map.get(txid).cloned().flatten()
    });
    let _ = activity
        .update_channel_close(channel_id, |existing, close_txs, _| {
            let mut entry = existing?;
            if entry.finalized {
                return None;
            }
            let ActivityKind::ChannelClose {
                closing_type,
                status: CloseActivityStatus::Settled,
                ..
            } = entry.kind
            else {
                return None;
            };
            let ready =
                channel_close_finalized(settled, closing_type, &close_txs, best_height, |txid| {
                    status_map.get(txid).cloned().flatten()
                });
            if !ready {
                return None;
            }
            entry.finalized = true;
            Some((entry, close_txs))
        })
        .await?;
    Ok(())
}

/// Flips an unfinalized `cc_<channel_id>` row to `finalized: true` once both `ChannelManager`
/// and the on-chain wallet have committed its closing state at finalization depth.
pub(crate) async fn finalize_channel_close(
    node: &Arc<Node>,
    activity: &ActivityStore,
    channel_id: ChannelId,
) -> Result<ChannelCloseFinalization, ActivityStoreError> {
    let channels = node.list_channels();
    let balances = node.list_balances();
    finalize_channel_close_with(
        activity,
        channel_id,
        &channels,
        &balances,
        |id| node.is_channel_close_committed(id),
        |txids| node.onchain_payment().committed_tx_statuses(txids),
    )
    .await
}

async fn finalize_channel_close_with(
    activity: &ActivityStore,
    channel_id: ChannelId,
    channels: &[ChannelDetails],
    balances: &BalanceDetails,
    close_committed: impl FnOnce(ChannelId) -> bool,
    committed_statuses: impl FnOnce(&[Txid]) -> Option<(u32, Vec<(Txid, Option<OnchainTxStatus>)>)>,
) -> Result<ChannelCloseFinalization, ActivityStoreError> {
    if !close_committed(channel_id) {
        return Ok(ChannelCloseFinalization::Deferred);
    }
    let mut txid_set: BTreeSet<Txid> = activity
        .close_txids_for(&[channel_id])
        .await?
        .into_iter()
        .collect();
    for sweep in &balances.pending_balances_from_channel_closures {
        if sweep_channel_id(sweep) == Some(channel_id)
            && let Some((txid, _)) = sweep_txid_and_amount(sweep)
        {
            txid_set.insert(txid);
        }
    }
    let txids: Vec<Txid> = txid_set.into_iter().collect();
    let Some((best_height, statuses)) = committed_statuses(&txids) else {
        return Ok(ChannelCloseFinalization::Deferred);
    };
    let status_map: BTreeMap<Txid, Option<OnchainTxStatus>> = statuses.into_iter().collect();
    finalize_channel_close_using_statuses(
        activity,
        channel_id,
        channels,
        balances,
        best_height,
        &status_map,
    )
    .await?;
    Ok(ChannelCloseFinalization::Completed)
}

/// Outcome of startup finalization of committed on-chain activity rows.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StartupOnchainFinalization {
    Completed,
    Deferred,
}

/// Finalizes any unfinalized `od_`, `ab_`, and `cc_` rows in the live index whose transactions and
/// channel-close events are already committed at finalization depth in the node.
pub(crate) async fn finalize_committed_onchain_activity(
    node: &Arc<Node>,
    activity: &ActivityStore,
) -> Result<StartupOnchainFinalization, ActivityHookError> {
    let channels = node.list_channels();
    let balances = node.list_balances();
    finalize_committed_onchain_activity_with(
        activity,
        &channels,
        &balances,
        |channel_id| node.is_channel_close_committed(channel_id),
        |txids| node.onchain_payment().committed_tx_statuses(txids),
    )
    .await
    .map_err(ActivityHookError::Store)
}

#[expect(
    clippy::too_many_lines,
    reason = "collects unfinalized deposits, anchor bumps, and channel closes for one atomic committed-status query"
)]
async fn finalize_committed_onchain_activity_with(
    activity: &ActivityStore,
    channels: &[ChannelDetails],
    balances: &BalanceDetails,
    close_committed: impl Fn(ChannelId) -> bool,
    committed_statuses: impl FnOnce(&[Txid]) -> Option<(u32, Vec<(Txid, Option<OnchainTxStatus>)>)>,
) -> Result<StartupOnchainFinalization, ActivityStoreError> {
    let mut unfinalized_deposits = Vec::new();
    let mut unfinalized_anchors = Vec::new();
    let mut unfinalized_closes = Vec::new();
    for entry in activity.live_entries().await {
        if entry.finalized {
            continue;
        }
        match entry.kind {
            ActivityKind::AnchorBump {
                confirmations,
                status: OnchainActivityStatus::Confirmed | OnchainActivityStatus::Conflicted,
                txid,
                ..
            } if confirmations >= FINALIZATION_DEPTH => {
                unfinalized_anchors.push(txid);
            }
            ActivityKind::ChannelClose {
                channel_id,
                status: CloseActivityStatus::Settled,
                ..
            } => {
                unfinalized_closes.push(channel_id);
            }
            ActivityKind::OnchainDeposit {
                confirmations,
                payment_id,
                status: OnchainActivityStatus::Confirmed | OnchainActivityStatus::Conflicted,
                txid,
                ..
            } if confirmations >= FINALIZATION_DEPTH => {
                unfinalized_deposits.push((payment_id, txid));
            }
            _ => {}
        }
    }
    if unfinalized_deposits.is_empty()
        && unfinalized_anchors.is_empty()
        && unfinalized_closes.is_empty()
    {
        return Ok(StartupOnchainFinalization::Completed);
    }
    let committed_closes: Vec<ChannelId> = unfinalized_closes
        .iter()
        .copied()
        .filter(|&channel_id| close_committed(channel_id))
        .collect();
    let has_uncommitted_close = committed_closes.len() < unfinalized_closes.len();
    if unfinalized_deposits.is_empty()
        && unfinalized_anchors.is_empty()
        && committed_closes.is_empty()
    {
        return Ok(StartupOnchainFinalization::Deferred);
    }

    let mut txid_set: BTreeSet<Txid> = unfinalized_deposits
        .iter()
        .map(|(_, txid)| *txid)
        .chain(unfinalized_anchors.iter().copied())
        .collect();
    if !committed_closes.is_empty() {
        for txid in activity.close_txids_for(&committed_closes).await? {
            txid_set.insert(txid);
        }
        for sweep in &balances.pending_balances_from_channel_closures {
            if let Some(channel_id) = sweep_channel_id(sweep)
                && committed_closes.contains(&channel_id)
                && let Some((txid, _)) = sweep_txid_and_amount(sweep)
            {
                txid_set.insert(txid);
            }
        }
    }
    let txids: Vec<Txid> = txid_set.into_iter().collect();
    let Some((best_height, statuses)) = committed_statuses(&txids) else {
        return Ok(StartupOnchainFinalization::Deferred);
    };
    let status_map: BTreeMap<Txid, Option<OnchainTxStatus>> = statuses.into_iter().collect();
    for (payment_id, txid) in unfinalized_deposits {
        if onchain_status_and_depth(status_map.get(&txid).and_then(Option::as_ref), best_height).2 {
            finalize_onchain_deposit(activity, payment_id).await?;
        }
    }
    for txid in unfinalized_anchors {
        if onchain_status_and_depth(status_map.get(&txid).and_then(Option::as_ref), best_height).2 {
            finalize_anchor_bump(activity, txid).await?;
        }
    }
    for channel_id in committed_closes {
        finalize_channel_close_using_statuses(
            activity,
            channel_id,
            channels,
            balances,
            best_height,
            &status_map,
        )
        .await?;
    }
    Ok(if has_uncommitted_close {
        StartupOnchainFinalization::Deferred
    } else {
        StartupOnchainFinalization::Completed
    })
}

/// Flips an unfinalized `lr_<claim_id>` row to `finalized: true` after the engine commits the claim.
pub(crate) async fn finalize_ln_receive(
    activity: &ActivityStore,
    claim_id: PaymentId,
) -> Result<(), ActivityStoreError> {
    let id = ActivityId::LnReceive(claim_id);
    let _ = activity
        .modify_entry(id, |existing| {
            let mut entry = existing?;
            if entry.finalized {
                return None;
            }
            entry.finalized = true;
            Some(entry)
        })
        .await?;
    Ok(())
}

/// Finalizes any unfinalized `lr_` rows in the live index whose claim is already committed in LDK.
pub(crate) async fn finalize_committed_ln_receives(
    node: &Arc<Node>,
    activity: &ActivityStore,
) -> Result<(), ActivityHookError> {
    let unfinalized: Vec<(PaymentHash, PaymentId)> = activity
        .live_entries()
        .await
        .into_iter()
        .filter_map(|entry| match entry.kind {
            ActivityKind::LnReceive {
                payment_hash,
                payment_id,
                ..
            } if !entry.finalized => Some((payment_hash, payment_id)),
            _ => None,
        })
        .collect();
    if unfinalized.is_empty() {
        return Ok(());
    }
    for (payment_hash, claim_id) in unfinalized {
        if node
            .is_claim_committed_async(payment_hash, claim_id)
            .await
            .map_err(ActivityHookError::Node)?
        {
            finalize_ln_receive(activity, claim_id).await?;
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LnSendPendingMode {
    AllowRetryOfFailed,
    Initial,
}

/// The payment hash an `ls_` entry already holds.
const fn recorded_hash(existing: Option<&ActivityEntry>) -> Option<PaymentHash> {
    match existing {
        Some(ActivityEntry {
            kind: ActivityKind::LnSend { payment_hash, .. },
            ..
        }) => *payment_hash,
        _ => None,
    }
}

async fn record_ln_send_pending(
    activity: &ActivityStore,
    payment_id: PaymentId,
    payment_hash: Option<PaymentHash>,
    amount: Msat,
    mode: LnSendPendingMode,
    now_secs: u64,
) -> Result<(), ActivityStoreError> {
    let id = ActivityId::LnSend(payment_id);
    let _ = activity
        .modify_entry(id, |existing| {
            let created_at_secs = match existing.as_ref() {
                Some(_) if mode == LnSendPendingMode::Initial => return None,
                Some(entry)
                    if entry.finalized
                        || matches!(
                            entry.kind,
                            ActivityKind::LnSend {
                                status: LnSendActivityStatus::Settled,
                                ..
                            }
                        ) =>
                {
                    return None;
                }
                Some(entry) => entry.created_at_secs,
                None => now_secs,
            };
            Some(ActivityEntry {
                created_at_secs,
                finalized: false,
                kind: ActivityKind::LnSend {
                    amount,
                    failure: None,
                    fee: None,
                    payment_hash: payment_hash.or_else(|| recorded_hash(existing.as_ref())),
                    payment_id,
                    status: LnSendActivityStatus::Pending,
                },
            })
        })
        .await?;
    Ok(())
}

/// Reads the payment record and updates `ls_` under [`ActivityStore::lock_ln_send`] after the node
/// accepted a send. A success is left to its event, which carries the fee.
pub(crate) async fn record_ln_send_handed_over_locked<F>(
    activity: &ActivityStore,
    payment_id: PaymentId,
    payment_hash: Option<PaymentHash>,
    amount: Msat,
    now_secs: u64,
    read_record: impl FnOnce() -> F,
) -> Result<(), ActivityStoreError>
where
    F: Future<Output = Option<PaymentRecord>>,
{
    let _guard = activity.lock_ln_send().await;
    let record = read_record().await;
    record_ln_send_after_handover(
        activity,
        payment_id,
        payment_hash,
        amount,
        record.as_ref(),
        now_secs,
    )
    .await
}

async fn record_ln_send_after_handover(
    activity: &ActivityStore,
    payment_id: PaymentId,
    payment_hash: Option<PaymentHash>,
    amount: Msat,
    record: Option<&PaymentRecord>,
    now_secs: u64,
) -> Result<(), ActivityStoreError> {
    let effective_amount = record
        .and_then(|record| record.details.amount_msat)
        .map_or(amount, Msat);
    let mode = match record {
        Some(record) => match record.details.status {
            PaymentStatus::Failed => {
                let reason = match record.failure {
                    Some(FailureProvenance::Recorded(reason)) => reason,
                    Some(FailureProvenance::Legacy) | None => None,
                };
                return record_ln_send_failed(
                    activity,
                    payment_id,
                    payment_hash,
                    Some(effective_amount),
                    reason,
                    now_secs,
                )
                .await;
            }
            PaymentStatus::Pending => LnSendPendingMode::AllowRetryOfFailed,
            PaymentStatus::Succeeded => return Ok(()),
        },
        // Nothing shows what attempt a row on file belongs to.
        None => LnSendPendingMode::Initial,
    };
    record_ln_send_pending(
        activity,
        payment_id,
        payment_hash,
        effective_amount,
        mode,
        now_secs,
    )
    .await
}

pub(crate) async fn record_ln_send_successful(
    activity: &ActivityStore,
    payment_id: PaymentId,
    payment_hash: Option<PaymentHash>,
    amount: Option<Msat>,
    fee: Option<Msat>,
    now_secs: u64,
) -> Result<(), ActivityStoreError> {
    let id = ActivityId::LnSend(payment_id);
    let mut missing_amount = false;
    let _ = activity
        .modify_entry(id, |existing| {
            let (created_at_secs, existing_amount) = match existing.as_ref() {
                Some(entry) => {
                    let prev_amount = match entry.kind {
                        ActivityKind::LnSend { amount, .. } => Some(amount),
                        _ => None,
                    };
                    (entry.created_at_secs, prev_amount)
                }
                None => (now_secs, None),
            };
            let Some(amount) = amount.or(existing_amount) else {
                missing_amount = true;
                return None;
            };
            Some(ActivityEntry {
                created_at_secs,
                finalized: true,
                kind: ActivityKind::LnSend {
                    amount,
                    failure: None,
                    fee,
                    payment_hash: payment_hash.or_else(|| recorded_hash(existing.as_ref())),
                    payment_id,
                    status: LnSendActivityStatus::Settled,
                },
            })
        })
        .await?;
    if missing_amount {
        log::warn!("ln_send {payment_id} succeeded with no recorded amount; suspending reconcile");
        activity.mark_corrupt().await;
    }
    Ok(())
}

pub(crate) async fn record_ln_send_failed(
    activity: &ActivityStore,
    payment_id: PaymentId,
    payment_hash: Option<PaymentHash>,
    amount: Option<Msat>,
    reason: Option<PaymentFailureReason>,
    now_secs: u64,
) -> Result<(), ActivityStoreError> {
    let id = ActivityId::LnSend(payment_id);
    let failure = SendFailure::from(reason);
    let _ = activity
        .modify_entry(id, |existing| {
            let (created_at_secs, existing_amount) = match existing.as_ref() {
                Some(entry)
                    if entry.finalized
                        || matches!(
                            entry.kind,
                            ActivityKind::LnSend {
                                status: LnSendActivityStatus::Settled,
                                ..
                            }
                        ) =>
                {
                    return None;
                }
                Some(entry) => {
                    let prev_amount = match entry.kind {
                        ActivityKind::LnSend { amount, .. } => Some(amount),
                        _ => None,
                    };
                    (entry.created_at_secs, prev_amount)
                }
                None => (now_secs, None),
            };
            let amount = amount.or(existing_amount)?;
            Some(ActivityEntry {
                created_at_secs,
                finalized: false,
                kind: ActivityKind::LnSend {
                    amount,
                    failure: Some(failure),
                    fee: None,
                    payment_hash: payment_hash.or_else(|| recorded_hash(existing.as_ref())),
                    payment_id,
                    status: LnSendActivityStatus::Failed,
                },
            })
        })
        .await?;
    Ok(())
}

/// Whether an `os_` row may finalize; `Defer` while its send stays in `Sends::open`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum OnchainSendFinalization {
    Allow,
    Defer,
}

pub(crate) fn project_onchain_send(
    id: OnchainSendId,
    send: &OnchainSend,
    view: &SendView,
    finalization: OnchainSendFinalization,
    existing_created_at: Option<u64>,
    now_secs: u64,
) -> ActivityEntry {
    let payment = send.payment(id, view);
    let address = send.request.address.to_string();
    let (status, txid, confirmations, cost_fee, finalized) = match payment.state {
        OnchainSendState::Failed(_) => (
            OnchainSendActivityStatus::Failed,
            None,
            0,
            None,
            !view.is_open(send),
        ),
        OnchainSendState::Negotiating => {
            (OnchainSendActivityStatus::Negotiating, None, 0, None, false)
        }
        OnchainSendState::Signed(signed) => {
            let txid = signed.version.txid;
            let cost_fee = signed.version.cost.map(|cost| Msat::from(cost.fee));
            match signed.state {
                SignedState::Confirmed { confirmations } => {
                    let depth = confirmations.get();
                    (
                        OnchainSendActivityStatus::Confirmed,
                        Some(txid),
                        depth,
                        cost_fee,
                        depth >= FINALIZATION_DEPTH,
                    )
                }
                SignedState::Confirming => (
                    OnchainSendActivityStatus::Confirming,
                    Some(txid),
                    0,
                    cost_fee,
                    false,
                ),
                SignedState::Conflicted => (
                    OnchainSendActivityStatus::Conflicted,
                    Some(txid),
                    0,
                    cost_fee,
                    !view.is_open(send),
                ),
            }
        }
    };
    let delta = txid.and_then(|txid| view.tx_deltas.get(&txid).copied());
    let is_direct = matches!(send.attempt.kind, AttemptKind::Direct { .. })
        && txid.is_none_or(|txid| !view.splices.rounds.iter().any(|round| round.txid == txid));
    let amount = payment.built_amount.map(Msat::from);
    let fee = cost_fee.or_else(|| delta.and_then(|d| d.fee_sats.map(|s| Msat::from(Sat(s)))));
    let is_canonical = if is_direct {
        delta.is_none_or(|d| d.is_canonical)
    } else {
        true
    };
    let returned_to_wallet = match (is_direct, amount, fee, delta) {
        (true, Some(built_amount), Some(tx_fee), Some(d)) => direct_send_returned_to_wallet(
            built_amount,
            tx_fee,
            Sat(d.sent_sats),
            Sat(d.received_sats),
        ),
        (false, _, _, Some(d)) => splice_out_returned_to_wallet(Sat(d.received_sats)),
        _ => Msat(0),
    };
    ActivityEntry {
        created_at_secs: existing_created_at.unwrap_or(now_secs),
        finalized: finalized && finalization == OnchainSendFinalization::Allow,
        kind: ActivityKind::OnchainSend {
            address,
            amount,
            confirmations,
            fee,
            id,
            is_canonical,
            returned_to_wallet,
            status,
            txid,
        },
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum OnchainSendWriteMode {
    UpdateExistingOnly,
    Upsert,
}

#[expect(
    clippy::too_many_arguments,
    reason = "co-writes on-chain send extra_ops and activity row in one batch"
)]
pub(crate) async fn record_onchain_send_with_ops<P: PreCommitPolicy>(
    activity: &ActivityStore,
    id: OnchainSendId,
    send: &OnchainSend,
    view: &SendView,
    mode: OnchainSendWriteMode,
    finalization: OnchainSendFinalization,
    now_secs: u64,
    extra_ops: Vec<BatchOp>,
    on_pre_commit_kv_error: P,
) -> Result<(), P::Error> {
    let key = ActivityId::OnchainSend(id);
    let _ = activity
        .modify_entry_with_extra_ops(key, extra_ops, on_pre_commit_kv_error, |existing| {
            let existing_created_at = match existing.as_ref() {
                None if mode == OnchainSendWriteMode::UpdateExistingOnly => return None,
                None => None,
                Some(entry) if entry.finalized => {
                    let is_retry_of_failed = matches!(
                        entry.kind,
                        ActivityKind::OnchainSend {
                            status: OnchainSendActivityStatus::Failed,
                            ..
                        }
                    ) && !matches!(send.recorded, Recorded::Failed(_));
                    if !is_retry_of_failed {
                        return None;
                    }
                    Some(entry.created_at_secs)
                }
                Some(entry) => Some(entry.created_at_secs),
            };
            Some(project_onchain_send(
                id,
                send,
                view,
                finalization,
                existing_created_at,
                now_secs,
            ))
        })
        .await?;
    Ok(())
}

pub(crate) async fn record_onchain_send(
    activity: &ActivityStore,
    id: OnchainSendId,
    send: &OnchainSend,
    view: &SendView,
    mode: OnchainSendWriteMode,
    finalization: OnchainSendFinalization,
    now_secs: u64,
) -> Result<(), ActivityStoreError> {
    record_onchain_send_with_ops(
        activity,
        id,
        send,
        view,
        mode,
        finalization,
        now_secs,
        Vec::new(),
        PreCommitActivityFailure::AbortBatch,
    )
    .await
    .map_err(|err| match err {
        ModifyBatchError::Activity(source) => source,
        ModifyBatchError::BatchWrite(source) => ActivityStoreError::Kv(source),
    })
}

/// Which outcomes six blocks deep an update of an existing `si_` row may finalise.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SpliceInFinalizePolicy {
    /// Confirmed or conflicted: the splice-in's record is being removed.
    AllowAll,
    /// Confirmed only: the record remains, and a conflicted candidate may not be the winner.
    ConfirmedOnly,
    /// Neither.
    Never,
}

/// Whether a write of an `si_` row may create a missing row or only update an existing one.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SpliceInRowUpdate {
    /// Update an existing unfinalised row; a missing row was folded or predates the feed.
    UpdateExisting(SpliceInFinalizePolicy),
    /// Create an unfinalised row if missing, or update an existing unfinalised one.
    UpsertUnfinalized,
}

#[expect(
    clippy::too_many_arguments,
    reason = "co-writes splice-in extra_ops and activity row in one batch"
)]
pub(crate) async fn record_splice_in_signed_with_ops<P: PreCommitPolicy>(
    activity: &ActivityStore,
    user_splice_id: LdkUserSpliceId,
    contribution: Option<RecordedContribution>,
    txid: Txid,
    tx_status: Option<OnchainTxStatus>,
    tx_delta: Option<WalletTxDelta>,
    best_height: u32,
    update: SpliceInRowUpdate,
    now_secs: u64,
    extra_ops: Vec<BatchOp>,
    on_pre_commit_kv_error: P,
) -> Result<(), P::Error> {
    let uid = UserSpliceId(user_splice_id.0);
    let id = ActivityId::SpliceIn(uid);
    let (status, confirmations, deep) =
        match onchain_status_and_depth(tx_status.as_ref(), best_height) {
            (OnchainActivityStatus::Confirmed, depth, fin) => {
                (SpliceInActivityStatus::Confirmed, depth, fin)
            }
            (OnchainActivityStatus::Conflicted, depth, fin) => {
                (SpliceInActivityStatus::Conflicted, depth, fin)
            }
            (OnchainActivityStatus::Unconfirmed, _, _) => {
                (SpliceInActivityStatus::Unconfirmed, 0, false)
            }
        };
    let finalized = deep
        && match update {
            SpliceInRowUpdate::UpdateExisting(SpliceInFinalizePolicy::AllowAll) => true,
            SpliceInRowUpdate::UpdateExisting(SpliceInFinalizePolicy::ConfirmedOnly) => {
                status == SpliceInActivityStatus::Confirmed
            }
            SpliceInRowUpdate::UpdateExisting(SpliceInFinalizePolicy::Never)
            | SpliceInRowUpdate::UpsertUnfinalized => false,
        };
    let create_if_missing = matches!(update, SpliceInRowUpdate::UpsertUnfinalized);
    let _ = activity
        .modify_entry_with_extra_ops(id, extra_ops, on_pre_commit_kv_error, |existing| {
            let (created_at_secs, prev_added, prev_fee) = match existing.as_ref() {
                Some(entry) if entry.finalized => return None,
                Some(entry) => match entry.kind {
                    ActivityKind::SpliceIn { added, fee, .. } => {
                        (entry.created_at_secs, Some(added), Some(fee))
                    }
                    _ => (entry.created_at_secs, None, None),
                },
                None if !create_if_missing => return None,
                None => (now_secs, None, None),
            };
            let added = contribution
                .map(|c| Msat::from(c.added))
                .or(prev_added)
                .unwrap_or(Msat(0));
            // The transaction's fee includes the LSP's share; the contribution's is the wallet's.
            let fee = contribution
                .map(|c| Msat::from(c.fee))
                .or_else(|| prev_fee.filter(|fee| *fee != Msat(0)))
                .or_else(|| tx_delta.and_then(|d| d.fee_sats.map(|s| Msat::from(Sat(s)))))
                .unwrap_or(Msat(0));
            Some(ActivityEntry {
                created_at_secs,
                finalized,
                kind: ActivityKind::SpliceIn {
                    added,
                    confirmations,
                    fee,
                    status,
                    txid: Some(txid),
                    user_splice_id: uid,
                },
            })
        })
        .await?;
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "keeps splice-in event fields together without an extra wrapper struct"
)]
pub(crate) async fn record_splice_in_signed(
    activity: &ActivityStore,
    user_splice_id: LdkUserSpliceId,
    contribution: Option<RecordedContribution>,
    txid: Txid,
    tx_status: Option<OnchainTxStatus>,
    tx_delta: Option<WalletTxDelta>,
    best_height: u32,
    update: SpliceInRowUpdate,
    now_secs: u64,
) -> Result<(), ActivityStoreError> {
    record_splice_in_signed_with_ops(
        activity,
        user_splice_id,
        contribution,
        txid,
        tx_status,
        tx_delta,
        best_height,
        update,
        now_secs,
        Vec::new(),
        PreCommitActivityFailure::AbortBatch,
    )
    .await
    .map_err(|err| match err {
        ModifyBatchError::Activity(source) => source,
        ModifyBatchError::BatchWrite(source) => ActivityStoreError::Kv(source),
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "co-writes splice-in failure extra_ops and activity row in one batch"
)]
pub(crate) async fn record_splice_in_failed_with_ops(
    activity: &ActivityStore,
    user_splice_id: LdkUserSpliceId,
    contribution: Option<RecordedContribution>,
    txid: Option<Txid>,
    status: SpliceInActivityStatus,
    now_secs: u64,
    extra_ops: Vec<BatchOp>,
    on_pre_commit_kv_error: PreCommitActivityFailure,
) -> Result<(), ModifyBatchError> {
    let uid = UserSpliceId(user_splice_id.0);
    let id = ActivityId::SpliceIn(uid);
    let _ = activity
        .modify_entry_with_extra_ops(id, extra_ops, on_pre_commit_kv_error, |existing| {
            let (created_at_secs, prev_added, prev_fee, prev_txid) = match existing.as_ref() {
                Some(entry) if entry.finalized => return None,
                Some(entry) => match entry.kind {
                    ActivityKind::SpliceIn {
                        added, fee, txid, ..
                    } => (entry.created_at_secs, Some(added), Some(fee), txid),
                    _ => (entry.created_at_secs, None, None, None),
                },
                None => (now_secs, None, None, None),
            };
            let added = contribution
                .map(|c| Msat::from(c.added))
                .or(prev_added)
                .unwrap_or(Msat(0));
            let fee = contribution
                .map(|c| Msat::from(c.fee))
                .or(prev_fee)
                .unwrap_or(Msat(0));
            Some(ActivityEntry {
                created_at_secs,
                finalized: true,
                kind: ActivityKind::SpliceIn {
                    added,
                    confirmations: 0,
                    fee,
                    status,
                    txid: txid.or(prev_txid),
                    user_splice_id: uid,
                },
            })
        })
        .await?;
    Ok(())
}

#[cfg(test)]
pub(crate) async fn record_splice_in_failed(
    activity: &ActivityStore,
    user_splice_id: LdkUserSpliceId,
    contribution: Option<RecordedContribution>,
    txid: Option<Txid>,
    status: SpliceInActivityStatus,
    now_secs: u64,
) -> Result<(), ActivityStoreError> {
    record_splice_in_failed_with_ops(
        activity,
        user_splice_id,
        contribution,
        txid,
        status,
        now_secs,
        Vec::new(),
        PreCommitActivityFailure::AbortBatch,
    )
    .await
    .map_err(|err| match err {
        ModifyBatchError::Activity(source) => source,
        ModifyBatchError::BatchWrite(source) => ActivityStoreError::Kv(source),
    })
}

/// Backfills `added` and authoritative wallet `fee` on a splice-in row alongside `extra_ops`.
pub(crate) async fn backfill_splice_in_contribution_with_ops<P: PreCommitPolicy>(
    activity: &ActivityStore,
    user_splice_id: LdkUserSpliceId,
    contribution: RecordedContribution,
    create_failed_if_missing: bool,
    now_secs: u64,
    extra_ops: Vec<BatchOp>,
    on_pre_commit_kv_error: P,
) -> Result<(), P::Error> {
    let uid = UserSpliceId(user_splice_id.0);
    let id = ActivityId::SpliceIn(uid);
    let _ = activity
        .modify_entry_with_extra_ops(id, extra_ops, on_pre_commit_kv_error, |existing| {
            match existing {
                None if create_failed_if_missing => Some(ActivityEntry {
                    created_at_secs: now_secs,
                    finalized: true,
                    kind: ActivityKind::SpliceIn {
                        added: Msat::from(contribution.added),
                        confirmations: 0,
                        fee: Msat::from(contribution.fee),
                        status: SpliceInActivityStatus::Failed,
                        txid: None,
                        user_splice_id: uid,
                    },
                }),
                None => None,
                Some(mut entry) => {
                    let ActivityKind::SpliceIn {
                        ref mut added,
                        ref mut fee,
                        ..
                    } = entry.kind
                    else {
                        return None;
                    };
                    if *added != Msat(0) {
                        return None;
                    }
                    *added = Msat::from(contribution.added);
                    *fee = Msat::from(contribution.fee);
                    Some(entry)
                }
            }
        })
        .await?;
    Ok(())
}

/// Backfills `added` and authoritative wallet `fee` on a splice-in row whose outcome arrived
/// before `splice_in_with_inputs` returned, preserving status, confirmations, txid, and finality.
pub(crate) async fn backfill_splice_in_contribution(
    activity: &ActivityStore,
    user_splice_id: LdkUserSpliceId,
    contribution: RecordedContribution,
    create_failed_if_missing: bool,
    now_secs: u64,
) -> Result<(), ActivityStoreError> {
    backfill_splice_in_contribution_with_ops(
        activity,
        user_splice_id,
        contribution,
        create_failed_if_missing,
        now_secs,
        Vec::new(),
        PreCommitActivityFailure::AbortBatch,
    )
    .await
    .map_err(|err| match err {
        ModifyBatchError::Activity(source) => source,
        ModifyBatchError::BatchWrite(source) => ActivityStoreError::Kv(source),
    })
}

pub(crate) const fn splice_discard_status(reason: SpliceDiscardReason) -> SpliceInActivityStatus {
    match reason {
        SpliceDiscardReason::Abandoned | SpliceDiscardReason::Superseded => {
            SpliceInActivityStatus::Failed
        }
        SpliceDiscardReason::ChannelClosed | SpliceDiscardReason::Conflicted => {
            SpliceInActivityStatus::Conflicted
        }
    }
}

fn build_onchain_deposit_entry(
    payment_id: PaymentId,
    source: &impl ActivitySource,
    unspent: &[UnspentOutput],
    best_height: u32,
    existing_created_at: Option<u64>,
    now_secs: u64,
) -> Result<DepositBuildOutcome, NodeError> {
    let record = match source.onchain_tx_record(&payment_id) {
        Err(NodeError::CorruptPaymentRecord) => {
            log::warn!("passing over corrupt on-chain record {payment_id} for activity feed");
            return Ok(DepositBuildOutcome::Corrupt);
        }
        Err(err) => return Err(err),
        Ok(None) => return Ok(DepositBuildOutcome::Skip),
        Ok(Some(record)) => record,
    };
    let PaymentKind::Onchain { txid, .. } = record.kind else {
        return Ok(DepositBuildOutcome::Skip);
    };
    let delta = source.tx_wallet_delta(&txid);
    let amount = delta
        .map(|d| Msat::from(Sat(d.received_sats.saturating_sub(d.sent_sats))))
        .or_else(|| record.amount_msat.map(Msat));
    let Some(amount) = amount else {
        return Ok(DepositBuildOutcome::Corrupt);
    };
    let (status, confirmations, finalized) =
        onchain_status_and_depth(source.tx_status(&txid).as_ref(), best_height);
    let in_balance = matches!(status, OnchainActivityStatus::Confirmed)
        || (matches!(status, OnchainActivityStatus::Unconfirmed)
            && unspent.iter().any(|utxo| utxo.outpoint.txid == txid));
    Ok(DepositBuildOutcome::Entry(ActivityEntry {
        created_at_secs: existing_created_at.unwrap_or(now_secs),
        finalized,
        kind: ActivityKind::OnchainDeposit {
            amount,
            confirmations,
            in_balance,
            payment_id,
            status,
            txid,
        },
    }))
}

enum DepositBuildOutcome {
    Corrupt,
    Entry(ActivityEntry),
    Skip,
}

fn build_anchor_bump_entry(
    txid: Txid,
    channel_id: Option<ChannelId>,
    source: &impl ActivitySource,
    best_height: u32,
    existing_created_at: Option<u64>,
    now_secs: u64,
) -> ActivityEntry {
    let delta = source.tx_wallet_delta(&txid);
    let fee = delta.and_then(|d| anchor_bump_fee(Sat(d.sent_sats), Sat(d.received_sats)));
    let is_canonical = delta.is_some_and(|d| d.is_canonical);
    let (status, confirmations, finalized) =
        onchain_status_and_depth(source.tx_status(&txid).as_ref(), best_height);
    ActivityEntry {
        created_at_secs: existing_created_at.unwrap_or(now_secs),
        finalized,
        kind: ActivityKind::AnchorBump {
            channel_id,
            confirmations,
            fee,
            is_canonical,
            status,
            txid,
        },
    }
}

#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "applies channel close event fields alongside source and finalization policy"
)]
async fn apply_channel_close_event(
    activity: &ActivityStore,
    source: &impl ActivitySource,
    channel_id: ChannelId,
    reason: Option<&ClosureReason>,
    last_local_balance_msat: Option<u64>,
    channel_funding_txo: Option<OutPoint>,
    finalization: Phase1Finalization,
    now_secs: u64,
) -> Result<(ClosingType, bool), ActivityStoreError> {
    let defer = finalization == Phase1Finalization::DeferToPhase2;
    let best_height = source.best_block_height();
    let channels = source.list_channels();
    let balances = source.list_balances();
    let revoked = has_revoked_balance(&balances, channel_id);
    let incoming_type = closure_type_with_balance(
        reason,
        last_local_balance_msat,
        channel_funding_txo.is_some(),
        revoked,
    );
    let settled = channel_close_is_settled(channel_id, &channels, &balances, |txid| {
        source.tx_status(txid)
    });
    let unlock_height = channel_close_unlock_height(&balances, channel_id);
    let has_pending = channel_has_pending_balance(&balances, channel_id);
    let mut resolved = None;
    let mut defer_finalize = false;
    let outcome = activity
        .update_channel_close(channel_id, |existing, mut close_txs, _| {
            let zero_balance_skip = existing.is_none()
                && close_txs.txs.is_empty()
                && close_txs.close_txid.is_none()
                && !has_pending
                && (last_local_balance_msat == Some(0)
                    || (channel_funding_txo.is_none() && last_local_balance_msat.is_none()));
            if zero_balance_skip {
                return None;
            }
            let was_finalized = existing.as_ref().is_some_and(|entry| entry.finalized);
            if !was_finalized {
                retain_confirmed_close_txs(&mut close_txs, |txid| source.tx_status_fetch(txid));
            }
            update_close_settled_height(&mut close_txs, settled, best_height);
            let (created_at_secs, existing_type, existing_txo) = match existing.as_ref() {
                Some(entry) => match entry.kind {
                    ActivityKind::ChannelClose {
                        closing_type,
                        funding_txo,
                        ..
                    } => (entry.created_at_secs, Some(closing_type), funding_txo),
                    _ => (entry.created_at_secs, None, None),
                },
                None => (now_secs, None, None),
            };
            let closing_type = merge_closing_type(existing_type, incoming_type, revoked);
            resolved = Some(closing_type);
            let funding_txo = channel_funding_txo.or(existing_txo);
            let (claimed, fee) = recompute_close_totals(&close_txs);
            let status = if settled {
                CloseActivityStatus::Settled
            } else {
                CloseActivityStatus::Closing
            };
            let ready_to_finalize =
                channel_close_finalized(settled, closing_type, &close_txs, best_height, |txid| {
                    source.tx_status(txid)
                });
            let finalized = if defer {
                was_finalized
            } else {
                was_finalized || ready_to_finalize
            };
            defer_finalize = defer && !was_finalized && ready_to_finalize;
            Some((
                ActivityEntry {
                    created_at_secs,
                    finalized,
                    kind: ActivityKind::ChannelClose {
                        channel_id,
                        claimed,
                        closing_type,
                        fee,
                        funding_txo,
                        status,
                        unlock_height,
                    },
                },
                close_txs,
            ))
        })
        .await?;
    if let Some(closing_type) = resolved {
        return Ok((closing_type, defer_finalize));
    }
    if let ModifyOutcome::PassedOverCorrupt { .. } = outcome {
        // Corrupt close_txs_ metadata skips updating cc_, so any readable row remains authoritative.
        match activity
            .read_entry(ActivityId::ChannelClose(channel_id))
            .await
        {
            Err(ActivityStoreError::CorruptEntry { .. }) => {}
            Err(err) => return Err(err),
            Ok(Some(ActivityEntry {
                kind: ActivityKind::ChannelClose { closing_type, .. },
                ..
            })) => return Ok((closing_type, false)),
            Ok(_) => {}
        }
    }
    Ok((merge_closing_type(None, incoming_type, revoked), false))
}

#[expect(
    clippy::too_many_arguments,
    reason = "attaches a confirmed close/sweep transaction alongside source and finalization policy"
)]
async fn attach_confirmed_tx_to_close(
    activity: &ActivityStore,
    source: &impl ActivitySource,
    channel_id: ChannelId,
    txid: Txid,
    attachment: Option<AttachedCloseTx>,
    is_close_tx: bool,
    finalization: Phase1Finalization,
    now_secs: u64,
) -> Result<bool, ActivityStoreError> {
    let defer = finalization == Phase1Finalization::DeferToPhase2;
    let best_height = source.best_block_height();
    let channels = source.list_channels();
    let balances = source.list_balances();
    let revoked = has_revoked_balance(&balances, channel_id);
    let settled =
        channel_close_is_settled(channel_id, &channels, &balances, |id| source.tx_status(id));
    let unlock_height = channel_close_unlock_height(&balances, channel_id);
    let mut defer_finalize = false;
    let _ = activity
        .update_channel_close(channel_id, |existing, mut close_txs, checkpoint_count| {
            // Skip late sweeps for closes already folded so reconciliation absorbs them once.
            if !is_close_tx && existing.is_none() && checkpoint_count > 0 {
                return None;
            }
            let was_finalized = existing.as_ref().is_some_and(|entry| entry.finalized);
            if !was_finalized {
                retain_confirmed_close_txs(&mut close_txs, |id| source.tx_status_fetch(id));
            }
            // A replay sees fewer sweeper entries, so it must not replace what is attached.
            if let Some(tx) = attachment {
                close_txs
                    .txs
                    .entry(txid)
                    .and_modify(|attached| {
                        if attached.fee.is_none() {
                            attached.fee = tx.fee;
                        }
                    })
                    .or_insert(tx);
            }
            if is_close_tx {
                close_txs.close_txid = Some(txid);
            }
            update_close_settled_height(&mut close_txs, settled, best_height);
            let (created_at_secs, existing_type, existing_txo) = match existing.as_ref() {
                Some(entry) => match entry.kind {
                    ActivityKind::ChannelClose {
                        closing_type,
                        funding_txo,
                        ..
                    } => (entry.created_at_secs, Some(closing_type), funding_txo),
                    _ => (entry.created_at_secs, None, None),
                },
                None => (now_secs, None, None),
            };
            let fallback_type = if attachment.is_some_and(|tx| tx.is_coop_close) {
                ClosingType::Cooperative {
                    channel_balance: None,
                }
            } else {
                ClosingType::Other
            };
            let closing_type = merge_closing_type(existing_type, fallback_type, revoked);
            let (claimed, fee) = recompute_close_totals(&close_txs);
            let status = if settled {
                CloseActivityStatus::Settled
            } else {
                CloseActivityStatus::Closing
            };
            let ready_to_finalize =
                channel_close_finalized(settled, closing_type, &close_txs, best_height, |id| {
                    source.tx_status(id)
                });
            let finalized = if defer {
                was_finalized
            } else {
                was_finalized || ready_to_finalize
            };
            defer_finalize = defer && !was_finalized && ready_to_finalize;
            Some((
                ActivityEntry {
                    created_at_secs,
                    finalized,
                    kind: ActivityKind::ChannelClose {
                        channel_id,
                        claimed,
                        closing_type,
                        fee,
                        funding_txo: existing_txo,
                        status,
                        unlock_height,
                    },
                },
                close_txs,
            ))
        })
        .await?;
    Ok(defer_finalize)
}

async fn refresh_live_channel_close(
    activity: &ActivityStore,
    source: &impl ActivitySource,
    channel_id: ChannelId,
    channels: &[ChannelDetails],
    balances: &BalanceDetails,
    best_height: u32,
    finalization: Phase1Finalization,
) -> Result<bool, ActivityStoreError> {
    let defer = finalization == Phase1Finalization::DeferToPhase2;
    let revoked = has_revoked_balance(balances, channel_id);
    let settled = channel_close_is_settled(channel_id, channels, balances, |txid| {
        source.tx_status(txid)
    });
    let unlock_height = channel_close_unlock_height(balances, channel_id);
    let mut defer_finalize = false;
    let _ = activity
        .update_channel_close(channel_id, |existing, mut close_txs, _| {
            let entry = existing?;
            if entry.finalized {
                return None;
            }
            let ActivityKind::ChannelClose {
                closing_type,
                funding_txo,
                ..
            } = entry.kind
            else {
                return None;
            };
            retain_confirmed_close_txs(&mut close_txs, |txid| source.tx_status_fetch(txid));
            update_close_settled_height(&mut close_txs, settled, best_height);
            let closing_type = merge_closing_type(Some(closing_type), ClosingType::Other, revoked);
            let (claimed, fee) = recompute_close_totals(&close_txs);
            let status = if settled {
                CloseActivityStatus::Settled
            } else {
                CloseActivityStatus::Closing
            };
            let ready_to_finalize =
                channel_close_finalized(settled, closing_type, &close_txs, best_height, |txid| {
                    source.tx_status(txid)
                });
            let finalized = if defer { false } else { ready_to_finalize };
            defer_finalize = defer && ready_to_finalize;
            let updated = ActivityEntry {
                created_at_secs: entry.created_at_secs,
                finalized,
                kind: ActivityKind::ChannelClose {
                    channel_id,
                    claimed,
                    closing_type,
                    fee,
                    funding_txo,
                    status,
                    unlock_height,
                },
            };
            Some((updated, close_txs))
        })
        .await?;
    Ok(defer_finalize)
}

#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "handles each OnchainSyncedTx variant and refreshes live entries in one pass"
)]
async fn apply_onchain_wallet_synced(
    kv: &KvStore,
    activity: &ActivityStore,
    source: &impl ActivitySource,
    txs: &[OnchainSyncedTx],
    live: &[ActivityEntry],
    active_splice_ins: &HashSet<UserSpliceId>,
    finalization: Phase1Finalization,
    now_secs: u64,
) -> Result<Vec<ActivityId>, ActivityHookError> {
    let defer = finalization == Phase1Finalization::DeferToPhase2;
    let best_height = source.best_block_height();
    let unspent = source.list_unspent();
    let balances = source.list_balances();
    let channels = source.list_channels();
    let mut seen_deposit_pids = HashSet::new();
    let mut touched_deposits = HashSet::new();
    let mut deferred_ids = HashSet::new();
    let mut deferred_entries = Vec::new();
    let mut touched_anchors = BTreeSet::new();
    let mut touched_closes = BTreeSet::new();

    for synced in txs {
        match (&synced.tx_type, synced.direction) {
            (None, PaymentDirection::Inbound) => {
                let Some(payment_id) = synced.payment_id else {
                    continue;
                };
                if !seen_deposit_pids.insert(payment_id) {
                    continue;
                }
                match build_onchain_deposit_entry(
                    payment_id,
                    source,
                    &unspent,
                    best_height,
                    None,
                    now_secs,
                )
                .map_err(ActivityHookError::Node)?
                {
                    DepositBuildOutcome::Corrupt => {
                        activity.mark_corrupt().await;
                    }
                    DepositBuildOutcome::Skip => {}
                    DepositBuildOutcome::Entry(entry) => {
                        let id = entry.id();
                        let should_finalize = entry.finalized;
                        let _ = activity
                            .modify_entry(id, |existing| {
                                let created_at_secs = existing
                                    .as_ref()
                                    .map_or(now_secs, |prev| prev.created_at_secs);
                                let finalized = if defer {
                                    existing.is_some_and(|prev| prev.finalized)
                                } else {
                                    entry.finalized
                                };
                                Some(ActivityEntry {
                                    created_at_secs,
                                    finalized,
                                    ..entry
                                })
                            })
                            .await?;
                        if defer && should_finalize && deferred_ids.insert(id) {
                            deferred_entries.push(id);
                        }
                        touched_deposits.insert(payment_id);
                    }
                }
            }
            (Some(TransactionType::AnchorBump { channel_id, .. }), _) => {
                let id = ActivityId::AnchorBump(synced.txid);
                let built = build_anchor_bump_entry(
                    synced.txid,
                    Some(*channel_id),
                    source,
                    best_height,
                    None,
                    now_secs,
                );
                let should_finalize = built.finalized;
                let _ = activity
                    .modify_entry(id, |existing| {
                        let created_at_secs = existing
                            .as_ref()
                            .map_or(now_secs, |prev| prev.created_at_secs);
                        let finalized = if defer {
                            existing.is_some_and(|prev| prev.finalized)
                        } else {
                            built.finalized
                        };
                        Some(ActivityEntry {
                            created_at_secs,
                            finalized,
                            ..built
                        })
                    })
                    .await?;
                if defer && should_finalize && deferred_ids.insert(id) {
                    deferred_entries.push(id);
                }
                touched_anchors.insert(synced.txid);
            }
            (Some(TransactionType::CooperativeClose { channel_id, .. }), _) => {
                if !matches!(
                    source.tx_status(&synced.txid),
                    Some(OnchainTxStatus::Confirmed { .. })
                ) {
                    continue;
                }
                let attachment =
                    source
                        .tx_wallet_delta(&synced.txid)
                        .map(|delta| AttachedCloseTx {
                            claimed: wallet_delta_claimed(delta),
                            fee: Some(Msat(0)),
                            is_coop_close: true,
                        });
                if attach_confirmed_tx_to_close(
                    activity,
                    source,
                    *channel_id,
                    synced.txid,
                    attachment,
                    true,
                    finalization,
                    now_secs,
                )
                .await?
                {
                    let id = ActivityId::ChannelClose(*channel_id);
                    if deferred_ids.insert(id) {
                        deferred_entries.push(id);
                    }
                }
                touched_closes.insert(*channel_id);
            }
            (Some(TransactionType::UnilateralClose { channel_id, .. }), _) => {
                if !matches!(
                    source.tx_status(&synced.txid),
                    Some(OnchainTxStatus::Confirmed { .. })
                ) {
                    continue;
                }
                if attach_confirmed_tx_to_close(
                    activity,
                    source,
                    *channel_id,
                    synced.txid,
                    None,
                    true,
                    finalization,
                    now_secs,
                )
                .await?
                {
                    let id = ActivityId::ChannelClose(*channel_id);
                    if deferred_ids.insert(id) {
                        deferred_entries.push(id);
                    }
                }
                touched_closes.insert(*channel_id);
            }
            (Some(TransactionType::Claim { channel_id, .. }), _) => {
                if !matches!(
                    source.tx_status(&synced.txid),
                    Some(OnchainTxStatus::Confirmed { .. })
                ) {
                    continue;
                }
                let Some(delta) = source.tx_wallet_delta(&synced.txid) else {
                    continue;
                };
                if attach_confirmed_tx_to_close(
                    activity,
                    source,
                    *channel_id,
                    synced.txid,
                    Some(AttachedCloseTx {
                        claimed: wallet_delta_claimed(delta),
                        fee: delta.fee_sats.map(|s| Msat::from(Sat(s))),
                        is_coop_close: false,
                    }),
                    false,
                    finalization,
                    now_secs,
                )
                .await?
                {
                    let id = ActivityId::ChannelClose(*channel_id);
                    if deferred_ids.insert(id) {
                        deferred_entries.push(id);
                    }
                }
                touched_closes.insert(*channel_id);
            }
            (
                Some(TransactionType::Sweep {
                    channels: sweep_chs,
                }),
                _,
            ) => {
                if !matches!(
                    source.tx_status(&synced.txid),
                    Some(OnchainTxStatus::Confirmed { .. })
                ) {
                    continue;
                }
                let Some(delta) = source.tx_wallet_delta(&synced.txid) else {
                    continue;
                };
                if let [only] = sweep_chs.as_slice() {
                    let channel_id = only.channel_id;
                    if attach_confirmed_tx_to_close(
                        activity,
                        source,
                        channel_id,
                        synced.txid,
                        Some(AttachedCloseTx {
                            claimed: wallet_delta_claimed(delta),
                            fee: delta.fee_sats.map(|s| Msat::from(Sat(s))),
                            is_coop_close: false,
                        }),
                        false,
                        finalization,
                        now_secs,
                    )
                    .await?
                    {
                        let id = ActivityId::ChannelClose(channel_id);
                        if deferred_ids.insert(id) {
                            deferred_entries.push(id);
                        }
                    }
                    touched_closes.insert(channel_id);
                } else if sweep_chs.len() > 1 {
                    let channel_ids: Vec<ChannelId> =
                        sweep_chs.iter().map(|ch| ch.channel_id).collect();
                    let matched = delta.fee_sats.map(Sat).and_then(|total_fee| {
                        let inputs = batch_sweep_inputs(
                            &balances.pending_balances_from_channel_closures,
                            synced.txid,
                            &channel_ids,
                            total_fee,
                            Sat(delta.received_sats),
                        )?;
                        Some((inputs, total_fee))
                    });
                    let Some((inputs, total_fee)) = matched else {
                        log::warn!(
                            "batch sweep {} of {} channels left unattached: fee {:?} sats, \
                             or their PendingSweepBalance entries do not account for it",
                            synced.txid,
                            sweep_chs.len(),
                            delta.fee_sats
                        );
                        continue;
                    };
                    let allocations = split_batch_sweep_fee(&inputs, total_fee);
                    for alloc in allocations {
                        if attach_confirmed_tx_to_close(
                            activity,
                            source,
                            alloc.channel_id,
                            synced.txid,
                            Some(AttachedCloseTx {
                                claimed: alloc.claimed,
                                fee: Some(Msat::from(alloc.fee)),
                                is_coop_close: false,
                            }),
                            false,
                            finalization,
                            now_secs,
                        )
                        .await?
                        {
                            let id = ActivityId::ChannelClose(alloc.channel_id);
                            if deferred_ids.insert(id) {
                                deferred_entries.push(id);
                            }
                        }
                        touched_closes.insert(alloc.channel_id);
                    }
                }
            }
            (
                Some(TransactionType::Funding { .. } | TransactionType::InteractiveFunding { .. }),
                _,
            )
            | (None, PaymentDirection::Outbound) => {}
        }
    }

    for entry in live {
        match entry.kind {
            ActivityKind::OnchainDeposit { payment_id, .. } => {
                if touched_deposits.contains(&payment_id) {
                    continue;
                }
                match build_onchain_deposit_entry(
                    payment_id,
                    source,
                    &unspent,
                    best_height,
                    Some(entry.created_at_secs),
                    now_secs,
                )
                .map_err(ActivityHookError::Node)?
                {
                    DepositBuildOutcome::Corrupt => {
                        activity.mark_corrupt().await;
                    }
                    DepositBuildOutcome::Entry(mut updated) => {
                        let should_finalize = updated.finalized;
                        if defer {
                            updated.finalized = entry.finalized;
                        }
                        let mut matched_unfinalized = false;
                        if updated != *entry || (defer && should_finalize && !entry.finalized) {
                            let _ = activity
                                .modify_entry(entry.id(), |current| {
                                    if current.as_ref() != Some(entry) {
                                        return None;
                                    }
                                    matched_unfinalized = !entry.finalized;
                                    (updated != *entry).then_some(updated)
                                })
                                .await?;
                        }
                        if defer
                            && should_finalize
                            && matched_unfinalized
                            && deferred_ids.insert(entry.id())
                        {
                            deferred_entries.push(entry.id());
                        }
                    }
                    DepositBuildOutcome::Skip => {}
                }
            }
            ActivityKind::AnchorBump {
                channel_id, txid, ..
            } => {
                if touched_anchors.contains(&txid) {
                    continue;
                }
                let mut updated = build_anchor_bump_entry(
                    txid,
                    channel_id,
                    source,
                    best_height,
                    Some(entry.created_at_secs),
                    now_secs,
                );
                let should_finalize = updated.finalized;
                if defer {
                    updated.finalized = entry.finalized;
                }
                let mut matched_unfinalized = false;
                if updated != *entry || (defer && should_finalize && !entry.finalized) {
                    let _ = activity
                        .modify_entry(entry.id(), |current| {
                            if current.as_ref() != Some(entry) {
                                return None;
                            }
                            matched_unfinalized = !entry.finalized;
                            (updated != *entry).then_some(updated)
                        })
                        .await?;
                }
                if defer
                    && should_finalize
                    && matched_unfinalized
                    && deferred_ids.insert(entry.id())
                {
                    deferred_entries.push(entry.id());
                }
            }
            // Its splice-in's reconciliation writes the row, across every candidate.
            ActivityKind::SpliceIn { user_splice_id, .. }
                if active_splice_ins.contains(&user_splice_id) => {}
            ActivityKind::SpliceIn {
                user_splice_id,
                txid: Some(txid),
                added,
                fee,
                ..
            } => {
                let status = source.tx_status(&txid);
                let delta = source.tx_wallet_delta(&txid);
                let (next_status, confirmations, finalized) =
                    match onchain_status_and_depth(status.as_ref(), best_height) {
                        (OnchainActivityStatus::Confirmed, depth, fin) => {
                            (SpliceInActivityStatus::Confirmed, depth, fin)
                        }
                        (OnchainActivityStatus::Conflicted, depth, fin) => {
                            (SpliceInActivityStatus::Conflicted, depth, fin)
                        }
                        (OnchainActivityStatus::Unconfirmed, _, _) => {
                            (SpliceInActivityStatus::Unconfirmed, 0, false)
                        }
                    };
                let next_fee = if fee == Msat(0) {
                    delta
                        .and_then(|d| d.fee_sats.map(|s| Msat::from(Sat(s))))
                        .unwrap_or(fee)
                } else {
                    fee
                };
                let updated = ActivityEntry {
                    created_at_secs: entry.created_at_secs,
                    finalized,
                    kind: ActivityKind::SpliceIn {
                        added,
                        confirmations,
                        fee: next_fee,
                        status: next_status,
                        txid: Some(txid),
                        user_splice_id,
                    },
                };
                if updated != *entry {
                    let _splice_in_guard = kv.splice_in_lock.lock().await;
                    let has_active_record =
                        match kv.read_splice_in(LdkUserSpliceId(user_splice_id.0)).await {
                            Ok(Some(_)) | Err(KvError::CorruptRecord { .. }) => true,
                            Ok(None) => false,
                            Err(err) => {
                                return Err(ActivityHookError::Store(ActivityStoreError::Kv(err)));
                            }
                        };
                    if !has_active_record {
                        let _ = activity
                            .modify_entry(entry.id(), |current| {
                                (current.as_ref() == Some(entry)).then_some(updated)
                            })
                            .await?;
                    }
                }
            }
            ActivityKind::ChannelClose { channel_id, .. } => {
                if touched_closes.contains(&channel_id) {
                    continue;
                }
                if refresh_live_channel_close(
                    activity,
                    source,
                    channel_id,
                    &channels,
                    &balances,
                    best_height,
                    finalization,
                )
                .await?
                {
                    let id = ActivityId::ChannelClose(channel_id);
                    if deferred_ids.insert(id) {
                        deferred_entries.push(id);
                    }
                }
            }
            ActivityKind::LnReceive { .. }
            | ActivityKind::LnSend { .. }
            | ActivityKind::OnchainSend { .. }
            | ActivityKind::SpliceIn { txid: None, .. }
            | ActivityKind::Unattributed { .. } => {}
        }
    }

    Ok(deferred_entries)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Phase1Finalization {
    DeferToPhase2,
    Immediate,
}

/// Phase 1 activity persistence outputs needed by Phase 2 once the engine commits.
#[derive(Debug, Default)]
pub(crate) struct ActivityEventOutcome {
    pub(crate) closing_type: Option<ClosingType>,
    pub(crate) finalize_onchain_entries: Vec<ActivityId>,
}

/// Applies activity persistence hooks for one node event strictly before engine commit.
/// Returns the merged [`ClosingType`] for `Event::ChannelClosed` so emitted events match `cc_`.
pub(crate) async fn handle_node_event_with(
    kv: &KvStore,
    activity: &ActivityStore,
    source: &impl ActivitySource,
    event: &Event,
    now_secs: u64,
) -> Result<Option<ClosingType>, ActivityHookError> {
    let live = if matches!(event, Event::OnchainWalletSynced { .. }) {
        activity.live_entries().await
    } else {
        Vec::new()
    };
    let active = active_splice_ins(kv, event).await?;
    handle_node_event_with_live(
        kv,
        activity,
        source,
        event,
        &live,
        &active,
        Phase1Finalization::Immediate,
        now_secs,
    )
    .await
    .map(|outcome| outcome.closing_type)
}

/// Phase 1 activity handler using an explicit [`ActivitySource`] with deferred deposit and
/// Lightning-receive finalization, matching live [`handle_node_event`].
#[cfg(test)]
pub(crate) async fn handle_node_event_phase1_with(
    kv: &KvStore,
    activity: &ActivityStore,
    source: &impl ActivitySource,
    event: &Event,
    now_secs: u64,
) -> Result<ActivityEventOutcome, ActivityHookError> {
    let live = if matches!(event, Event::OnchainWalletSynced { .. }) {
        activity.live_entries().await
    } else {
        Vec::new()
    };
    let active = active_splice_ins(kv, event).await?;
    handle_node_event_with_live(
        kv,
        activity,
        source,
        event,
        &live,
        &active,
        Phase1Finalization::DeferToPhase2,
        now_secs,
    )
    .await
}

/// The splice-ins whose `tender / splice_ins` record owns their `si_` row (spec 03), for the one
/// event that would otherwise update it.
async fn active_splice_ins(
    kv: &KvStore,
    event: &Event,
) -> Result<HashSet<UserSpliceId>, ActivityStoreError> {
    if !matches!(event, Event::OnchainWalletSynced { .. }) {
        return Ok(HashSet::new());
    }
    let records = kv
        .list_splice_ins()
        .await
        .map_err(ActivityStoreError::Kv)?
        .records;
    Ok(records
        .iter()
        .map(|record| UserSpliceId(record.user_splice_id.0))
        .collect())
}

#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "shares live snapshot, active splice-ins, and finalization policy across replay and live paths"
)]
async fn handle_node_event_with_live(
    kv: &KvStore,
    activity: &ActivityStore,
    source: &impl ActivitySource,
    event: &Event,
    live: &[ActivityEntry],
    active_splice_ins: &HashSet<UserSpliceId>,
    finalization: Phase1Finalization,
    now_secs: u64,
) -> Result<ActivityEventOutcome, ActivityHookError> {
    match event {
        Event::ChannelClosed {
            channel_id,
            reason,
            last_local_balance_msat,
            channel_funding_txo,
            ..
        } => {
            let (closing_type, defer_finalize) = apply_channel_close_event(
                activity,
                source,
                *channel_id,
                reason.as_ref(),
                *last_local_balance_msat,
                *channel_funding_txo,
                finalization,
                now_secs,
            )
            .await?;
            let finalize_onchain_entries = if defer_finalize {
                vec![ActivityId::ChannelClose(*channel_id)]
            } else {
                Vec::new()
            };
            return Ok(ActivityEventOutcome {
                closing_type: Some(closing_type),
                finalize_onchain_entries,
            });
        }
        Event::OnchainWalletSynced { txs, .. } => {
            let finalize_onchain_entries = apply_onchain_wallet_synced(
                kv,
                activity,
                source,
                txs,
                live,
                active_splice_ins,
                finalization,
                now_secs,
            )
            .await?;
            return Ok(ActivityEventOutcome {
                closing_type: None,
                finalize_onchain_entries,
            });
        }
        Event::PaymentFailed {
            payment_id,
            payment_hash,
            reason,
        } => {
            handle_payment_failed(
                activity,
                source,
                payment_id,
                *payment_hash,
                *reason,
                now_secs,
            )
            .await?;
        }
        Event::PaymentReceived {
            payment_id,
            payment_hash,
            amount_msat,
            claim_id,
            counterparty_skimmed_fee_msat,
            ..
        } => {
            let fee = match counterparty_skimmed_fee_msat {
                Some(fee) => Msat(*fee),
                None => match read_payment_record_lenient(source, payment_id)
                    .map_err(ActivityHookError::Node)?
                {
                    PaymentRecordLookup::Found(record) => skimmed_fee_msat(&record),
                    PaymentRecordLookup::Corrupt => {
                        activity.mark_corrupt().await;
                        Msat(0)
                    }
                    PaymentRecordLookup::Missing => Msat(0),
                },
            };
            let entry_claim_id = claim_id.unwrap_or(*payment_id);
            let finalized = match finalization {
                Phase1Finalization::DeferToPhase2 => false,
                Phase1Finalization::Immediate => source
                    .is_claim_committed(*payment_hash, entry_claim_id)
                    .map_err(ActivityHookError::Node)?,
            };
            record_ln_receive(
                activity,
                entry_claim_id,
                *payment_hash,
                *amount_msat,
                fee,
                finalized,
                now_secs,
            )
            .await?;
        }
        Event::PaymentSuccessful {
            payment_id,
            payment_hash,
            fee_paid_msat,
            ..
        } => {
            let (amount, record_fee) = match read_payment_record_lenient(source, payment_id)
                .map_err(ActivityHookError::Node)?
            {
                PaymentRecordLookup::Found(record) => (
                    record.details.amount_msat.map(Msat),
                    record.details.fee_paid_msat.map(Msat),
                ),
                PaymentRecordLookup::Corrupt => {
                    activity.mark_corrupt().await;
                    (None, None)
                }
                PaymentRecordLookup::Missing => (None, None),
            };
            let fee = fee_paid_msat.map(Msat).or(record_fee);
            record_ln_send_successful(
                activity,
                *payment_id,
                Some(*payment_hash),
                amount,
                fee,
                now_secs,
            )
            .await?;
        }
        _ => {}
    }
    Ok(ActivityEventOutcome::default())
}

async fn handle_payment_failed(
    activity: &ActivityStore,
    source: &impl ActivitySource,
    payment_id: &PaymentId,
    payment_hash: Option<PaymentHash>,
    reason: Option<PaymentFailureReason>,
    now_secs: u64,
) -> Result<(), ActivityHookError> {
    let (amount, effective_reason) =
        match read_payment_record_lenient(source, payment_id).map_err(ActivityHookError::Node)? {
            PaymentRecordLookup::Found(record) => {
                // A retry that is in flight or settled makes this failure stale.
                if record.details.status != PaymentStatus::Failed {
                    return Ok(());
                }
                let recorded_reason = match record.failure {
                    Some(FailureProvenance::Recorded(recorded)) => recorded,
                    Some(FailureProvenance::Legacy) | None => reason,
                };
                (record.details.amount_msat.map(Msat), recorded_reason)
            }
            PaymentRecordLookup::Corrupt => {
                activity.mark_corrupt().await;
                (None, reason)
            }
            PaymentRecordLookup::Missing => (None, reason),
        };
    record_ln_send_failed(
        activity,
        *payment_id,
        payment_hash,
        amount,
        effective_reason,
        now_secs,
    )
    .await?;
    Ok(())
}

/// Applies an event that ends a Lightning send, reading its payment record and writing its `ls_`
/// entry under [`ActivityStore::lock_ln_send`].
async fn handle_ln_send_event_locked<S, F>(
    kv: &KvStore,
    activity: &ActivityStore,
    event: &Event,
    now_secs: u64,
    read_record: impl FnOnce() -> F,
) -> Result<(), ActivityHookError>
where
    S: ActivitySource,
    F: Future<Output = Result<S, ActivityHookError>>,
{
    let _guard = activity.lock_ln_send().await;
    let source = read_record().await?;
    let _ = handle_node_event_with_live(
        kv,
        activity,
        &source,
        event,
        &[],
        &HashSet::new(),
        Phase1Finalization::DeferToPhase2,
        now_secs,
    )
    .await?;
    Ok(())
}

/// Snapshot of blocking node reads for one event in the live event loop.
enum NodeEventSnapshot {
    ChannelClosed {
        balances: BalanceDetails,
        best_height: u32,
        channels: Vec<ChannelDetails>,
        tx_statuses: BTreeMap<Txid, Option<OnchainTxStatus>>,
    },
    None,
    OnchainWalletSynced {
        balances: BalanceDetails,
        best_height: u32,
        channels: Vec<ChannelDetails>,
        onchain_records: HashMap<PaymentId, Result<Option<PaymentDetails>, NodeError>>,
        payment_records: HashMap<PaymentId, Result<Option<PaymentRecord>, NodeError>>,
        tx_deltas: BTreeMap<Txid, Option<WalletTxDelta>>,
        tx_statuses: BTreeMap<Txid, Option<OnchainTxStatus>>,
        unspent: Vec<UnspentOutput>,
    },
    PaymentRecord {
        payment_id: PaymentId,
        record: Result<Option<PaymentRecord>, NodeError>,
    },
}

struct SnapshotSource(NodeEventSnapshot);

impl ActivitySource for SnapshotSource {
    fn best_block_height(&self) -> u32 {
        match &self.0 {
            NodeEventSnapshot::ChannelClosed { best_height, .. }
            | NodeEventSnapshot::OnchainWalletSynced { best_height, .. } => *best_height,
            _ => 0,
        }
    }

    fn is_claim_committed(
        &self,
        _payment_hash: PaymentHash,
        _claim_id: PaymentId,
    ) -> Result<bool, NodeError> {
        Ok(false)
    }

    fn list_balances(&self) -> BalanceDetails {
        match &self.0 {
            NodeEventSnapshot::ChannelClosed { balances, .. }
            | NodeEventSnapshot::OnchainWalletSynced { balances, .. } => balances.clone(),
            _ => empty_balances(),
        }
    }

    fn list_channels(&self) -> Vec<ChannelDetails> {
        match &self.0 {
            NodeEventSnapshot::ChannelClosed { channels, .. }
            | NodeEventSnapshot::OnchainWalletSynced { channels, .. } => channels.clone(),
            _ => Vec::new(),
        }
    }

    fn list_unspent(&self) -> Vec<UnspentOutput> {
        match &self.0 {
            NodeEventSnapshot::OnchainWalletSynced { unspent, .. } => unspent.clone(),
            _ => Vec::new(),
        }
    }

    fn onchain_tx_record(
        &self,
        payment_id: &PaymentId,
    ) -> Result<Option<PaymentDetails>, NodeError> {
        match &self.0 {
            NodeEventSnapshot::OnchainWalletSynced {
                onchain_records, ..
            } => onchain_records.get(payment_id).cloned().unwrap_or(Ok(None)),
            _ => Ok(None),
        }
    }

    fn payment_record(&self, payment_id: &PaymentId) -> Result<Option<PaymentRecord>, NodeError> {
        match &self.0 {
            NodeEventSnapshot::PaymentRecord {
                payment_id: id,
                record,
            } if id == payment_id => record.clone(),
            NodeEventSnapshot::OnchainWalletSynced {
                payment_records, ..
            } => payment_records.get(payment_id).cloned().unwrap_or(Ok(None)),
            _ => Ok(None),
        }
    }

    fn tx_status(&self, txid: &Txid) -> Option<OnchainTxStatus> {
        match &self.0 {
            NodeEventSnapshot::ChannelClosed { tx_statuses, .. }
            | NodeEventSnapshot::OnchainWalletSynced { tx_statuses, .. } => {
                tx_statuses.get(txid).cloned().flatten()
            }
            _ => None,
        }
    }

    fn tx_status_fetch(&self, txid: &Txid) -> TxStatusFetch {
        match &self.0 {
            NodeEventSnapshot::ChannelClosed { tx_statuses, .. }
            | NodeEventSnapshot::OnchainWalletSynced { tx_statuses, .. } => tx_statuses
                .get(txid)
                .map_or(TxStatusFetch::NotFetched, |status| {
                    TxStatusFetch::Known(status.clone())
                }),
            _ => TxStatusFetch::NotFetched,
        }
    }

    fn tx_wallet_delta(&self, txid: &Txid) -> Option<WalletTxDelta> {
        match &self.0 {
            NodeEventSnapshot::OnchainWalletSynced { tx_deltas, .. } => {
                tx_deltas.get(txid).copied().flatten()
            }
            _ => None,
        }
    }
}

fn empty_balances() -> BalanceDetails {
    BalanceDetails {
        total_onchain_balance_sats: 0,
        spendable_onchain_balance_sats: 0,
        total_anchor_channels_reserve_sats: 0,
        total_lightning_balance_sats: 0,
        lightning_balances: Vec::new(),
        pending_balances_from_channel_closures: Vec::new(),
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "collects one consistent snapshot asynchronously without spawn_blocking"
)]
async fn snapshot_for_event_async(
    node: &Node,
    event: &Event,
    live: &[ActivityEntry],
    extra_close_txids: &[Txid],
) -> NodeEventSnapshot {
    match event {
        Event::ChannelClosed { channel_id, .. } => {
            let channels = node.list_channels();
            let balances = node.list_balances();
            let onchain = node.onchain_payment();
            let best_height = onchain.best_block_height();
            let mut tx_statuses = BTreeMap::new();
            for &txid in extra_close_txids {
                tx_statuses
                    .entry(txid)
                    .or_insert_with(|| onchain.tx_status(&txid));
            }
            for sweep in &balances.pending_balances_from_channel_closures {
                if sweep_channel_id(sweep) == Some(*channel_id)
                    && let Some((txid, _)) = sweep_txid_and_amount(sweep)
                {
                    tx_statuses.insert(txid, onchain.tx_status(&txid));
                }
            }
            NodeEventSnapshot::ChannelClosed {
                balances,
                best_height,
                channels,
                tx_statuses,
            }
        }
        Event::OnchainWalletSynced { txs, .. } => {
            let onchain = node.onchain_payment();
            let best_height = onchain.best_block_height();
            let unspent = onchain.list_unspent();
            let balances = node.list_balances();
            let channels = node.list_channels();
            let mut onchain_records = HashMap::new();
            let mut tx_deltas = BTreeMap::new();
            let mut tx_statuses = BTreeMap::new();

            for &txid in extra_close_txids {
                tx_statuses
                    .entry(txid)
                    .or_insert_with(|| onchain.tx_status(&txid));
            }
            let mut fetch_tx = |txid: Txid| {
                tx_statuses
                    .entry(txid)
                    .or_insert_with(|| onchain.tx_status(&txid));
                tx_deltas
                    .entry(txid)
                    .or_insert_with(|| onchain.tx_wallet_delta(&txid));
            };
            let mut deposit_pids = Vec::new();
            for synced in txs {
                fetch_tx(synced.txid);
                if synced.tx_type.is_none()
                    && synced.direction == PaymentDirection::Inbound
                    && let Some(pid) = synced.payment_id
                {
                    deposit_pids.push(pid);
                }
            }
            for sweep in &balances.pending_balances_from_channel_closures {
                if let Some((txid, _)) = sweep_txid_and_amount(sweep) {
                    fetch_tx(txid);
                }
            }
            for entry in live {
                match entry.kind {
                    ActivityKind::AnchorBump { txid, .. }
                    | ActivityKind::SpliceIn {
                        txid: Some(txid), ..
                    } => fetch_tx(txid),
                    ActivityKind::OnchainDeposit {
                        payment_id, txid, ..
                    } => {
                        fetch_tx(txid);
                        deposit_pids.push(payment_id);
                    }
                    _ => {}
                }
            }
            for pid in deposit_pids {
                if onchain_records.contains_key(&pid) {
                    continue;
                }
                let res = node.onchain_tx_record_async(&pid).await;
                if let Ok(Some(ref rec)) = res
                    && let PaymentKind::Onchain { txid, .. } = rec.kind
                {
                    fetch_tx(txid);
                }
                onchain_records.insert(pid, res);
            }
            NodeEventSnapshot::OnchainWalletSynced {
                balances,
                best_height,
                channels,
                onchain_records,
                payment_records: HashMap::new(),
                tx_deltas,
                tx_statuses,
                unspent,
            }
        }
        _ => NodeEventSnapshot::None,
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "fast-paths payment events asynchronously without blocking and dispatches snapshots"
)]
pub(crate) async fn handle_node_event(
    node: &Arc<Node>,
    kv: &KvStore,
    activity: &ActivityStore,
    event: &Event,
    now_secs: u64,
) -> Result<ActivityEventOutcome, ActivityHookError> {
    // Live PaymentReceived events carry counterparty_skimmed_fee_msat directly so Phase 1 makes
    // zero Node calls and leaves finalized=false until Phase 2 runs post-commit.
    if let Event::PaymentReceived {
        payment_id,
        payment_hash,
        amount_msat,
        claim_id,
        counterparty_skimmed_fee_msat: Some(fee),
        ..
    } = event
    {
        record_ln_receive(
            activity,
            claim_id.unwrap_or(*payment_id),
            *payment_hash,
            *amount_msat,
            Msat(*fee),
            false,
            now_secs,
        )
        .await?;
        return Ok(ActivityEventOutcome::default());
    }
    if let Event::PaymentReceived { payment_id, .. } = event {
        let record = node.payment_record_async(payment_id).await;
        let source = SnapshotSource(NodeEventSnapshot::PaymentRecord {
            payment_id: *payment_id,
            record,
        });
        return handle_node_event_with_live(
            kv,
            activity,
            &source,
            event,
            &[],
            &HashSet::new(),
            Phase1Finalization::DeferToPhase2,
            now_secs,
        )
        .await;
    }
    if let Event::PaymentFailed { payment_id, .. } | Event::PaymentSuccessful { payment_id, .. } =
        event
    {
        let payment_id = *payment_id;
        handle_ln_send_event_locked(kv, activity, event, now_secs, || async move {
            let record = node.payment_record_async(&payment_id).await;
            Ok(SnapshotSource(NodeEventSnapshot::PaymentRecord {
                payment_id,
                record,
            }))
        })
        .await?;
        return Ok(ActivityEventOutcome::default());
    }
    let needs_node = matches!(
        event,
        Event::ChannelClosed { .. } | Event::OnchainWalletSynced { .. }
    );
    if !needs_node {
        return Ok(ActivityEventOutcome::default());
    }
    let live = if matches!(event, Event::OnchainWalletSynced { .. }) {
        activity.live_entries().await
    } else {
        Vec::new()
    };
    let close_channels: Vec<ChannelId> = match event {
        Event::ChannelClosed { channel_id, .. } => vec![*channel_id],
        Event::OnchainWalletSynced { txs, .. } => {
            let mut ids: BTreeSet<ChannelId> = live
                .iter()
                .filter_map(|entry| match entry.kind {
                    ActivityKind::ChannelClose { channel_id, .. } => Some(channel_id),
                    _ => None,
                })
                .collect();
            for synced in txs {
                match &synced.tx_type {
                    Some(
                        TransactionType::Claim { channel_id, .. }
                        | TransactionType::CooperativeClose { channel_id, .. }
                        | TransactionType::UnilateralClose { channel_id, .. },
                    ) => {
                        ids.insert(*channel_id);
                    }
                    Some(TransactionType::Sweep { channels }) => {
                        for ch in channels {
                            ids.insert(ch.channel_id);
                        }
                    }
                    _ => {}
                }
            }
            ids.into_iter().collect()
        }
        _ => Vec::new(),
    };
    let extra_close_txids = if close_channels.is_empty() {
        Vec::new()
    } else {
        activity.close_txids_for(&close_channels).await?
    };
    let snapshot = snapshot_for_event_async(node, event, &live, &extra_close_txids).await;
    let active = active_splice_ins(kv, event).await?;
    handle_node_event_with_live(
        kv,
        activity,
        &SnapshotSource(snapshot),
        event,
        &live,
        &active,
        Phase1Finalization::DeferToPhase2,
        now_secs,
    )
    .await
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum BaselineSeedError {
    #[error(transparent)]
    Activity(#[from] ActivityStoreError),
    #[error(transparent)]
    Kv(#[from] KvError),
    #[error("reading node state before activity baseline")]
    Node(#[source] NodeError),
    #[error("reading on-chain send {id} before activity baseline")]
    OnchainSend {
        id: OnchainSendId,
        #[source]
        source: SettleError,
    },
    #[error("seeding {kind} before activity baseline: task did not finish")]
    Shutdown {
        kind: &'static str,
        #[source]
        source: JoinError,
    },
}

struct OnchainSeedSnapshot {
    best_height: u32,
    corrupt_onchain_records: bool,
    deposit_payment_ids: BTreeSet<[u8; 32]>,
    onchain_records: HashMap<PaymentId, Result<Option<PaymentDetails>, NodeError>>,
    tx_deltas: BTreeMap<Txid, Option<WalletTxDelta>>,
    tx_statuses: BTreeMap<Txid, Option<OnchainTxStatus>>,
    unspent: Vec<UnspentOutput>,
}

impl ActivitySource for OnchainSeedSnapshot {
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
        empty_balances()
    }

    fn list_channels(&self) -> Vec<ChannelDetails> {
        Vec::new()
    }

    fn list_unspent(&self) -> Vec<UnspentOutput> {
        self.unspent.clone()
    }

    fn onchain_tx_record(
        &self,
        payment_id: &PaymentId,
    ) -> Result<Option<PaymentDetails>, NodeError> {
        self.onchain_records
            .get(payment_id)
            .cloned()
            .unwrap_or(Ok(None))
    }

    fn payment_record(&self, _payment_id: &PaymentId) -> Result<Option<PaymentRecord>, NodeError> {
        Ok(None)
    }

    fn tx_status(&self, txid: &Txid) -> Option<OnchainTxStatus> {
        self.tx_statuses.get(txid).cloned().flatten()
    }

    fn tx_status_fetch(&self, txid: &Txid) -> TxStatusFetch {
        self.tx_statuses
            .get(txid)
            .map_or(TxStatusFetch::NotFetched, |status| {
                TxStatusFetch::Known(status.clone())
            })
    }

    fn tx_wallet_delta(&self, txid: &Txid) -> Option<WalletTxDelta> {
        self.tx_deltas.get(txid).copied().flatten()
    }
}

trait BaselineNodeSource {
    async fn onchain_seed_snapshot(
        &self,
        splice_txids: Vec<Txid>,
    ) -> Result<OnchainSeedSnapshot, BaselineSeedError>;

    async fn send_view(
        &self,
        id: OnchainSendId,
        query: SendQuery,
    ) -> Result<SendView, BaselineSeedError>;
}

impl BaselineNodeSource for Arc<Node> {
    async fn onchain_seed_snapshot(
        &self,
        splice_txids: Vec<Txid>,
    ) -> Result<OnchainSeedSnapshot, BaselineSeedError> {
        let node = Arc::clone(self);
        Handle::current()
            .spawn_blocking(move || snapshot_onchain_for_baseline(&node, splice_txids))
            .await
            .map_err(|source| BaselineSeedError::Shutdown {
                kind: "unfinalized on-chain entries",
                source,
            })?
    }

    async fn send_view(
        &self,
        id: OnchainSendId,
        query: SendQuery,
    ) -> Result<SendView, BaselineSeedError> {
        let node = Arc::clone(self);
        Handle::current()
            .spawn_blocking(move || send_view_on_node(&node, id, query))
            .await
            .map_err(|source| BaselineSeedError::Shutdown {
                kind: "on-chain sends",
                source,
            })?
            .map_err(|source| BaselineSeedError::OnchainSend { id, source })
    }
}

fn snapshot_onchain_for_baseline(
    node: &Node,
    splice_txids: Vec<Txid>,
) -> Result<OnchainSeedSnapshot, BaselineSeedError> {
    let onchain = node.onchain_payment();
    let best_height = onchain.best_block_height();
    let unspent = onchain.list_unspent();
    let mut tx_statuses = BTreeMap::new();
    let mut tx_deltas = BTreeMap::new();
    let mut fetch_tx = |txid: Txid| {
        tx_statuses
            .entry(txid)
            .or_insert_with(|| onchain.tx_status(&txid));
        tx_deltas
            .entry(txid)
            .or_insert_with(|| onchain.tx_wallet_delta(&txid));
    };
    for txid in splice_txids {
        fetch_tx(txid);
    }

    let unconfirmed_external_txids: BTreeSet<Txid> = unspent
        .iter()
        .filter(|output| {
            !output.is_internal && output.confirmation_status == ConfirmationStatus::Unconfirmed
        })
        .map(|output| output.outpoint.txid)
        .collect();

    let mut corrupt_onchain_records = false;
    let mut deposit_payment_ids = BTreeSet::new();
    let mut onchain_records = HashMap::new();
    let mut unmatched_txids = BTreeSet::new();
    for txid in unconfirmed_external_txids {
        let pid = PaymentId(txid.to_byte_array());
        match node.onchain_tx_record(&pid) {
            Ok(Some(record)) => {
                if record.direction == PaymentDirection::Inbound
                    && let PaymentKind::Onchain {
                        txid: auth_txid,
                        tx_type: None,
                        ..
                    } = record.kind
                {
                    deposit_payment_ids.insert(record.id.0);
                    fetch_tx(auth_txid);
                    onchain_records.insert(record.id, Ok(Some(record)));
                }
            }
            Ok(None) => {
                unmatched_txids.insert(txid);
            }
            Err(NodeError::CorruptPaymentRecord) => {
                log::warn!("passing over corrupt on-chain record {pid} before activity baseline");
                corrupt_onchain_records = true;
            }
            Err(err) => return Err(BaselineSeedError::Node(err)),
        }
    }

    if !unmatched_txids.is_empty() {
        let mut page_token = None;
        loop {
            let page = node
                .list_onchain_tx_records(page_token)
                .map_err(BaselineSeedError::Node)?;
            for details in page.payments {
                if details.direction == PaymentDirection::Inbound
                    && let PaymentKind::Onchain {
                        txid,
                        tx_type: None,
                        ..
                    } = details.kind
                    && unmatched_txids.contains(&txid)
                {
                    deposit_payment_ids.insert(details.id.0);
                    fetch_tx(txid);
                    onchain_records.insert(details.id, Ok(Some(details)));
                }
            }
            match page.next_page_token {
                Some(token) => page_token = Some(token),
                None => break,
            }
        }
    }

    Ok(OnchainSeedSnapshot {
        best_height,
        corrupt_onchain_records,
        deposit_payment_ids,
        onchain_records,
        tx_deltas,
        tx_statuses,
        unspent,
    })
}

async fn seed_open_sends(
    source: &impl BaselineNodeSource,
    kv: &KvStore,
    activity: &ActivityStore,
    now_secs: u64,
) -> Result<(), BaselineSeedError> {
    let ids = kv.onchain_sends.open_ids();
    for id in ids {
        let held = kv.onchain_sends.lock(id).await;
        if !kv.onchain_sends.is_open(&held) {
            continue;
        }
        let Some(send) = (match kv.onchain_send(id).await {
            Ok(Some(send)) => Some(send),
            Ok(None) => None,
            Err(KvError::CorruptRecord { .. }) => {
                activity.mark_corrupt().await;
                None
            }
            Err(err) => return Err(BaselineSeedError::Kv(err)),
        }) else {
            continue;
        };
        let view = source.send_view(id, send.query(id)).await?;
        record_onchain_send(
            activity,
            id,
            &send,
            &view,
            OnchainSendWriteMode::Upsert,
            OnchainSendFinalization::Defer,
            now_secs,
        )
        .await?;
    }
    Ok(())
}

async fn seed_unfinalized_for_baseline_with(
    source: &impl BaselineNodeSource,
    kv: &KvStore,
    activity: &ActivityStore,
    now_secs: u64,
) -> Result<(), BaselineSeedError> {
    seed_open_sends(source, kv, activity, now_secs).await?;
    let splice_ins = match kv.list_splice_ins().await {
        Ok(records) => {
            if records.undecodable > 0 {
                activity.mark_corrupt().await;
            }
            records.records
        }
        Err(err) => return Err(BaselineSeedError::Kv(err)),
    };
    let mut signed_to_seed = Vec::new();
    for record in splice_ins {
        if let SpliceInRecordState::Signed { ref candidates } = record.state {
            let uid = UserSpliceId(record.user_splice_id.0);
            match activity.read_entry(ActivityId::SpliceIn(uid)).await {
                Ok(None) => signed_to_seed.push((
                    record.user_splice_id,
                    record.contribution,
                    candidates.clone(),
                )),
                Ok(Some(_)) => {}
                Err(ActivityStoreError::CorruptEntry { .. }) => {
                    activity.mark_corrupt().await;
                }
                Err(source) => return Err(BaselineSeedError::Activity(source)),
            }
        }
    }
    let splice_txids: Vec<Txid> = signed_to_seed
        .iter()
        .flat_map(|(_, _, candidates)| candidates.iter().map(|candidate| candidate.txid))
        .collect();
    let snapshot = source.onchain_seed_snapshot(splice_txids).await?;
    if snapshot.corrupt_onchain_records {
        activity.mark_corrupt().await;
    }
    for (ldk_uid, contribution, candidates) in signed_to_seed {
        let Some(reported) = reported_candidate(&candidates, |txid| snapshot.tx_status(&txid))
        else {
            continue;
        };
        let tx_status = snapshot.tx_status(&reported.txid);
        let tx_delta = snapshot.tx_wallet_delta(&reported.txid);
        record_splice_in_signed(
            activity,
            ldk_uid,
            reported.contribution.or(contribution),
            reported.txid,
            tx_status,
            tx_delta,
            snapshot.best_height,
            SpliceInRowUpdate::UpsertUnfinalized,
            now_secs,
        )
        .await?;
    }
    for raw_pid in &snapshot.deposit_payment_ids {
        let pid = PaymentId(*raw_pid);
        match activity.read_entry(ActivityId::OnchainDeposit(pid)).await {
            Ok(Some(_)) => continue,
            Ok(None) => {}
            Err(ActivityStoreError::CorruptEntry { .. }) => {
                activity.mark_corrupt().await;
                continue;
            }
            Err(err) => return Err(BaselineSeedError::Activity(err)),
        }
        match build_onchain_deposit_entry(
            pid,
            &snapshot,
            &snapshot.unspent,
            snapshot.best_height,
            None,
            now_secs,
        )
        .map_err(BaselineSeedError::Node)?
        {
            DepositBuildOutcome::Corrupt => {
                activity.mark_corrupt().await;
            }
            DepositBuildOutcome::Skip => {}
            DepositBuildOutcome::Entry(entry) => {
                let _ = activity.upsert_entry(entry).await?;
            }
        }
    }
    Ok(())
}

async fn reconcile_after_ack_with(
    source: &impl BaselineNodeSource,
    kv: &KvStore,
    activity: &ActivityStore,
    balance_snapshot: ReconcileBalanceSnapshot,
    wallet_started_at_secs: u64,
    pending_candidate: &mut Option<PendingCandidate>,
    now_secs: u64,
) -> Result<SettledReconcileResult, ActivityStoreError> {
    match activity.read_meta().await {
        Ok(meta) if meta.opening_balance.is_none() => {
            if let Err(err) =
                seed_unfinalized_for_baseline_with(source, kv, activity, now_secs).await
            {
                log::warn!("seeding unfinalized entries before activity baseline: {err}");
                *pending_candidate = None;
                return Ok(SettledReconcileResult::SeedFailed);
            }
        }
        Ok(_) | Err(ActivityStoreError::CorruptMeta(_)) => {}
        Err(err) => return Err(err),
    }
    let report = balance_snapshot.report;
    let settled_balance = Msat(
        report
            .balance
            .spendable
            .0
            .saturating_add(report.balance.pending.0),
    );
    let has_blocking_pending_part = report.pending.iter().any(is_blocking_pending_part);
    activity
        .reconcile_settled_snapshot(
            SettledReconcileSnapshot {
                balance_uncounted: report.uncounted,
                has_blocking_pending_part,
                has_negotiating_onchain_send: balance_snapshot.has_negotiating_onchain_send,
                has_pending_outbound_htlcs: balance_snapshot.has_pending_outbound_htlcs,
                lightning_synced_secs: report.synced.lightning.map(|d| d.as_secs()),
                now_secs,
                onchain_synced_secs: report.synced.onchain.map(|d| d.as_secs()),
                settled_balance,
                wallet_started_at_secs,
            },
            pending_candidate,
        )
        .await
}

pub(crate) async fn reconcile_after_ack(
    node: &Arc<Node>,
    kv: &KvStore,
    activity: &ActivityStore,
    balance_snapshot: ReconcileBalanceSnapshot,
    wallet_started_at_secs: u64,
    pending_candidate: &mut Option<PendingCandidate>,
    now_secs: u64,
) -> Result<SettledReconcileResult, ActivityStoreError> {
    reconcile_after_ack_with(
        node,
        kv,
        activity,
        balance_snapshot,
        wallet_started_at_secs,
        pending_candidate,
        now_secs,
    )
    .await
}

/// Applies read-only live status joins to unfinalized entries on an activity page without
/// mutating KV.
#[expect(
    clippy::too_many_lines,
    reason = "applies read-only live joins for every unfinalized activity kind in one pass"
)]
pub(crate) fn join_live_entries(
    entries: &mut [ActivityPageEntry],
    source: &impl ActivitySource,
    onchain_sends: &BTreeMap<OnchainSendId, (OnchainSend, SendView)>,
) {
    let any_live = entries.iter().any(|item| match item {
        ActivityPageEntry::Entry(entry) => !entry.finalized,
        ActivityPageEntry::Problem { .. } => false,
    });
    if !any_live {
        return;
    }
    let best_height = source.best_block_height();
    let unspent = source.list_unspent();
    let channels = source.list_channels();
    let balances = source.list_balances();

    for item in entries {
        let ActivityPageEntry::Entry(entry) = item else {
            continue;
        };
        if entry.finalized {
            continue;
        }
        match &mut entry.kind {
            ActivityKind::AnchorBump {
                confirmations,
                fee,
                is_canonical,
                status,
                txid,
                ..
            } => {
                if let Some(delta) = source.tx_wallet_delta(txid) {
                    *fee = anchor_bump_fee(Sat(delta.sent_sats), Sat(delta.received_sats));
                    *is_canonical = delta.is_canonical;
                }
                let (next_status, next_depth, _) =
                    onchain_status_and_depth(source.tx_status(txid).as_ref(), best_height);
                *status = next_status;
                *confirmations = next_depth;
            }
            ActivityKind::ChannelClose {
                channel_id,
                status,
                unlock_height,
                ..
            } => {
                *status = if channel_close_is_settled(*channel_id, &channels, &balances, |txid| {
                    source.tx_status(txid)
                }) {
                    CloseActivityStatus::Settled
                } else {
                    CloseActivityStatus::Closing
                };
                *unlock_height = channel_close_unlock_height(&balances, *channel_id);
            }
            ActivityKind::LnSend {
                amount,
                failure,
                fee,
                payment_hash,
                payment_id,
                status,
            } if *status == LnSendActivityStatus::Pending => {
                if let Ok(Some(record)) = source.payment_record(payment_id) {
                    *payment_hash = payment_hash.or_else(|| record.details.kind.payment_hash());
                    match record.details.status {
                        PaymentStatus::Succeeded => {
                            *status = LnSendActivityStatus::Settled;
                            *failure = None;
                            *fee = record.details.fee_paid_msat.map(Msat);
                            if let Some(msat) = record.details.amount_msat {
                                *amount = Msat(msat);
                            }
                        }
                        PaymentStatus::Failed => {
                            *status = LnSendActivityStatus::Failed;
                            *failure = match record.failure {
                                Some(FailureProvenance::Recorded(reason)) => {
                                    Some(SendFailure::from(reason))
                                }
                                Some(FailureProvenance::Legacy) | None => {
                                    Some(SendFailure::Unknown)
                                }
                            };
                            *fee = None;
                        }
                        PaymentStatus::Pending => {}
                    }
                }
            }
            ActivityKind::OnchainDeposit {
                amount,
                confirmations,
                in_balance,
                payment_id,
                status,
                txid,
            } => {
                if let Ok(Some(record)) = source.onchain_tx_record(payment_id)
                    && let PaymentKind::Onchain {
                        txid: auth_txid, ..
                    } = record.kind
                {
                    *txid = auth_txid;
                }
                if let Some(delta) = source.tx_wallet_delta(txid) {
                    *amount = Msat::from(Sat(delta.received_sats.saturating_sub(delta.sent_sats)));
                }
                let (next_status, next_depth, _) =
                    onchain_status_and_depth(source.tx_status(txid).as_ref(), best_height);
                *status = next_status;
                *confirmations = next_depth;
                *in_balance = matches!(next_status, OnchainActivityStatus::Confirmed)
                    || (matches!(next_status, OnchainActivityStatus::Unconfirmed)
                        && unspent.iter().any(|utxo| utxo.outpoint.txid == *txid));
            }
            ActivityKind::OnchainSend { id, .. } => {
                if let Some((send, view)) = onchain_sends.get(id) {
                    let projected = project_onchain_send(
                        *id,
                        send,
                        view,
                        OnchainSendFinalization::Allow,
                        Some(entry.created_at_secs),
                        entry.created_at_secs,
                    );
                    entry.kind = projected.kind;
                }
            }
            ActivityKind::SpliceIn {
                confirmations,
                fee,
                status,
                txid: Some(txid),
                ..
            } => {
                if *fee == Msat(0)
                    && let Some(delta) = source.tx_wallet_delta(txid)
                    && let Some(fee_sats) = delta.fee_sats
                {
                    *fee = Msat::from(Sat(fee_sats));
                }
                let (next_status, next_depth, _) =
                    onchain_status_and_depth(source.tx_status(txid).as_ref(), best_height);
                *status = match next_status {
                    OnchainActivityStatus::Confirmed => SpliceInActivityStatus::Confirmed,
                    OnchainActivityStatus::Conflicted => SpliceInActivityStatus::Conflicted,
                    OnchainActivityStatus::Unconfirmed => SpliceInActivityStatus::Unconfirmed,
                };
                *confirmations = next_depth;
            }
            ActivityKind::LnReceive { .. }
            | ActivityKind::LnSend { .. }
            | ActivityKind::SpliceIn { txid: None, .. }
            | ActivityKind::Unattributed { .. } => {}
        }
    }
}

/// Every node fact the live joins of `entries` read, taken in one pass.
fn snapshot_for_page(source: &impl ActivitySource, entries: &[ActivityEntry]) -> NodeEventSnapshot {
    let best_height = source.best_block_height();
    let unspent = source.list_unspent();
    let channels = source.list_channels();
    let balances = source.list_balances();
    let mut onchain_records = HashMap::new();
    let mut payment_records = HashMap::new();
    let mut tx_deltas = BTreeMap::new();
    let mut tx_statuses = BTreeMap::new();
    let mut fetch_tx = |txid: Txid| {
        tx_statuses
            .entry(txid)
            .or_insert_with(|| source.tx_status(&txid));
        tx_deltas
            .entry(txid)
            .or_insert_with(|| source.tx_wallet_delta(&txid));
    };
    for entry in entries {
        match entry.kind {
            ActivityKind::AnchorBump { txid, .. }
            | ActivityKind::SpliceIn {
                txid: Some(txid), ..
            } => fetch_tx(txid),
            ActivityKind::LnSend {
                payment_id,
                status: LnSendActivityStatus::Pending,
                ..
            } => {
                payment_records.insert(payment_id, source.payment_record(&payment_id));
            }
            ActivityKind::OnchainDeposit {
                payment_id, txid, ..
            } => {
                fetch_tx(txid);
                let rec = source.onchain_tx_record(&payment_id);
                if let Ok(Some(ref r)) = rec
                    && let PaymentKind::Onchain {
                        txid: auth_txid, ..
                    } = r.kind
                {
                    fetch_tx(auth_txid);
                }
                onchain_records.insert(payment_id, rec);
            }
            _ => {}
        }
    }
    for sweep in &balances.pending_balances_from_channel_closures {
        if let Some((txid, _)) = sweep_txid_and_amount(sweep) {
            fetch_tx(txid);
        }
    }
    NodeEventSnapshot::OnchainWalletSynced {
        balances,
        best_height,
        channels,
        onchain_records,
        payment_records,
        tx_deltas,
        tx_statuses,
        unspent,
    }
}

/// Reads one activity page from KV and applies read-only live joins to unfinalized entries.
///
/// `fetch` is not called for a page with none.
async fn read_activity_page<F, Fut>(
    activity: &ActivityStore,
    kv: &KvStore,
    cursor: Option<ActivityCursor>,
    runtime: &Handle,
    fetch: F,
) -> Result<ActivityPage<ActivityPageEntry>, ActivityPageError>
where
    F: FnOnce(Vec<ActivityEntry>, Vec<(OnchainSendId, SendQuery)>) -> Fut,
    Fut: Future<Output = Result<(NodeEventSnapshot, BTreeMap<OnchainSendId, SendView>), JoinError>>,
{
    let mut page = activity.read_page(cursor, runtime).await?;
    let any_live = page.entries.iter().any(|item| match item {
        ActivityPageEntry::Entry(entry) => !entry.finalized,
        ActivityPageEntry::Problem { .. } => false,
    });
    if !any_live {
        return Ok(page);
    }
    let next = page.next.clone();
    let mut send_queries = Vec::new();
    let mut sends_by_id = BTreeMap::new();
    for item in &page.entries {
        if let ActivityPageEntry::Entry(entry) = item
            && !entry.finalized
            && let ActivityKind::OnchainSend { id, .. } = entry.kind
            && let Ok(Some(send)) = kv.onchain_send(id).await
        {
            send_queries.push((id, send.query(id)));
            sends_by_id.insert(id, send);
        }
    }
    let entries_for_snapshot: Vec<ActivityEntry> = page
        .entries
        .iter()
        .filter_map(|item| match item {
            ActivityPageEntry::Entry(entry) if !entry.finalized => Some(entry.clone()),
            _ => None,
        })
        .collect();
    let (node_snapshot, send_views) = fetch(entries_for_snapshot, send_queries)
        .await
        .map_err(|source| ActivityPageError::Shutdown { next, source })?;
    let mut joined_sends = BTreeMap::new();
    for (id, send) in sends_by_id {
        if let Some(view) = send_views.get(&id) {
            joined_sends.insert(id, (send, view.clone()));
        }
    }
    join_live_entries(
        &mut page.entries,
        &SnapshotSource(node_snapshot),
        &joined_sends,
    );
    Ok(page)
}

impl Wallet {
    /// One page of unified wallet activity entries, newest first by creation order.
    ///
    /// Serves directly from `tender/activity` without waiting for the background index scan,
    /// applying read-only live status joins only to unfinalized entries.
    ///
    /// # Errors
    ///
    /// The cursor is invalid or rejected by the store, key listing fails, checkpoint metadata is
    /// corrupt, a store I/O error occurs, or the runtime shuts down.
    pub async fn activity(
        &self,
        cursor: Option<ActivityCursor>,
    ) -> Result<ActivityPage<ActivityPageEntry>, ActivityPageError> {
        let runtime = &self.runtime;
        read_activity_page(
            &self.activity,
            &self.kv,
            cursor,
            runtime,
            |entries, queries| {
                self.blocking(move |node| {
                    let snapshot = snapshot_for_page(node, &entries);
                    let send_views = queries
                        .into_iter()
                        .filter_map(|(id, query)| {
                            let view = send_view_on_node(node, id, query).ok()?;
                            Some((id, view))
                        })
                        .collect();
                    (snapshot, send_views)
                })
            },
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use crate::kv::signed;
    use std::cell::Cell;
    use std::sync::atomic::{AtomicBool, Ordering};

    use tender_core::activity::{
        ActivityStatus, MAX_UNATTRIBUTED_ENTRIES, MaxActivityEntries, Priced,
        ReconcileSuspendReason, UnattributedId,
    };
    use tender_core::balance::Balance;
    use tender_core::fee_rate::FeeRate;
    use tender_core::onchain_send::{Amount as SendAmount, ExactAmount, FeeSelection};
    use tender_ldk_engine::bitcoin::secp256k1::PublicKey;
    use tender_ldk_engine::bitcoin::{Address, BlockHash};
    use tender_ldk_engine::lightning::io;
    use tender_ldk_engine::lightning::util::persist::{
        KVStoreSync, PageToken, PaginatedKVStoreSync, PaginatedKVStoreSyncWrapper,
        PaginatedListResponse,
    };
    use tender_ldk_engine::payment::Channel as LdkChannel;
    use tender_ldk_engine::{UserChannelId, WalletTxDelta};

    use super::*;
    use crate::activity_store::{CheckpointStepOutcome, EntriesSum};
    use crate::balance::{BalanceReport, WalletSyncTimes};
    use crate::kv::SpliceInCandidate;
    use crate::kv::{
        ACTIVITY_CHECKPOINT_KEY, ACTIVITY_META_SECONDARY, ACTIVITY_SECONDARY, Memory,
        ONCHAIN_PAYMENTS_SECONDARY, PRIMARY, SPLICE_INS_SECONDARY, SpliceInRecord,
        kv_failing_reads,
    };
    use crate::onchain_sends::{
        Attempt, Built, DirectView, PreparedState, Recorded, Request, SignedRecord, SignedVersion,
        Splices,
    };

    fn txid(byte: u8) -> Txid {
        Txid::from_byte_array([byte; 32])
    }

    fn peer() -> PublicKey {
        "02eec7245d6b7d2ccb30380bfbe2a3648cd7a942653f5aa340edcea1f283686619"
            .parse()
            .unwrap()
    }

    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    fn confirmed_status(confirmations: u32) -> OnchainTxStatus {
        OnchainTxStatus::Confirmed {
            block_hash: BlockHash::all_zeros(),
            confirmations,
            height: 100,
        }
    }

    fn delta(
        sent_sats: u64,
        received_sats: u64,
        fee_sats: Option<u64>,
        is_canonical: bool,
    ) -> WalletTxDelta {
        WalletTxDelta {
            sent_sats,
            received_sats,
            fee_sats,
            is_canonical,
        }
    }

    fn onchain_record(
        id: PaymentId,
        kind: PaymentKind,
        amount_msat: Option<u64>,
        direction: PaymentDirection,
        status: PaymentStatus,
    ) -> PaymentDetails {
        payment_record(id, kind, amount_msat, None, direction, status).details
    }

    fn payment_record(
        id: PaymentId,
        kind: PaymentKind,
        amount_msat: Option<u64>,
        fee_paid_msat: Option<u64>,
        direction: PaymentDirection,
        status: PaymentStatus,
    ) -> PaymentRecord {
        PaymentRecord {
            details: PaymentDetails {
                id,
                kind,
                amount_msat,
                fee_paid_msat,
                direction,
                status,
                latest_update_timestamp: 1_000,
            },
            failure: None,
        }
    }

    #[derive(Default)]
    struct MockSource {
        balances: Option<BalanceDetails>,
        best_height: u32,
        channels: Vec<ChannelDetails>,
        onchain_records: HashMap<PaymentId, Result<Option<PaymentDetails>, NodeError>>,
        payment_records: HashMap<PaymentId, Result<Option<PaymentRecord>, NodeError>>,
        payment_record_calls: Cell<usize>,
        tx_deltas: BTreeMap<Txid, WalletTxDelta>,
        tx_status_calls: Cell<usize>,
        tx_statuses: BTreeMap<Txid, OnchainTxStatus>,
        unspent: Vec<UnspentOutput>,
    }

    impl ActivitySource for MockSource {
        fn best_block_height(&self) -> u32 {
            self.best_height
        }

        fn is_claim_committed(
            &self,
            _payment_hash: PaymentHash,
            _claim_id: PaymentId,
        ) -> Result<bool, NodeError> {
            Ok(true)
        }

        fn list_balances(&self) -> BalanceDetails {
            self.balances.clone().unwrap_or_else(empty_balances)
        }

        fn list_channels(&self) -> Vec<ChannelDetails> {
            self.channels.clone()
        }

        fn list_unspent(&self) -> Vec<UnspentOutput> {
            self.unspent.clone()
        }

        fn onchain_tx_record(
            &self,
            payment_id: &PaymentId,
        ) -> Result<Option<PaymentDetails>, NodeError> {
            self.onchain_records
                .get(payment_id)
                .cloned()
                .unwrap_or(Ok(None))
        }

        fn payment_record(
            &self,
            payment_id: &PaymentId,
        ) -> Result<Option<PaymentRecord>, NodeError> {
            self.payment_record_calls
                .set(self.payment_record_calls.get() + 1);
            self.payment_records
                .get(payment_id)
                .cloned()
                .unwrap_or(Ok(None))
        }

        fn tx_status(&self, txid: &Txid) -> Option<OnchainTxStatus> {
            self.tx_status_calls.set(self.tx_status_calls.get() + 1);
            self.tx_statuses.get(txid).cloned()
        }

        fn tx_wallet_delta(&self, txid: &Txid) -> Option<WalletTxDelta> {
            self.tx_deltas.get(txid).copied()
        }
    }

    fn make_store() -> (Arc<Memory>, KvStore, ActivityStore) {
        let memory = Arc::new(Memory::default());
        let kv = KvStore::from_store(PaginatedKVStoreSyncWrapper(Arc::clone(&memory)));
        let activity = ActivityStore::new(kv.clone());
        (memory, kv, activity)
    }

    async fn wait_scan(activity: &ActivityStore) {
        activity
            .spawn_index_scan(&Handle::current())
            .await
            .unwrap()
            .unwrap();
    }

    fn direct_send(address: &str, tx: Txid, amount_sats: u64, fee_sats: u64) -> OnchainSend {
        OnchainSend {
            request: Request {
                address: address.parse::<Address<_>>().unwrap().assume_checked(),
                amount: SendAmount::Exact(
                    ExactAmount::try_from(Msat::from(Sat(amount_sats))).unwrap(),
                ),
                fee: FeeSelection::default(),
            },
            attempt: Attempt {
                estimate: FeeRate::from_sat_per_kwu(500),
                kind: AttemptKind::Direct { version: 0 },
                built: Some(Built {
                    amount: Sat(amount_sats),
                    fee: Sat(fee_sats),
                }),
            },
            next_direct_version: 1,
            replaced: Vec::new(),
            recorded: Recorded::Signed(SignedRecord::one(SignedVersion {
                txid: tx,
                cost: Some(tender_core::onchain_send::Cost {
                    fee: Sat(fee_sats),
                    rate: FeeRate::from_sat_per_kwu(500),
                }),
            })),
        }
    }

    #[test]
    fn onchain_deposit_uses_authoritative_payment_record_txid_over_stale_synced_txid() {
        let (_, _, activity) = make_store();
        let pid = PaymentId([11; 32]);
        let stale_tx = txid(1);
        let auth_tx = txid(2);
        let mut source = MockSource {
            best_height: 110,
            ..MockSource::default()
        };
        source.onchain_records.insert(
            pid,
            Ok(Some(onchain_record(
                pid,
                PaymentKind::Onchain {
                    txid: auth_tx,
                    status: ConfirmationStatus::Confirmed {
                        block_hash: BlockHash::all_zeros(),
                        height: 100,
                        timestamp: 1_000,
                    },
                    tx_type: None,
                },
                Some(50_000_000),
                PaymentDirection::Inbound,
                PaymentStatus::Succeeded,
            ))),
        );
        source
            .tx_deltas
            .insert(stale_tx, delta(0, 10_000, None, false));
        source
            .tx_deltas
            .insert(auth_tx, delta(0, 50_000, None, true));
        source
            .tx_statuses
            .insert(stale_tx, OnchainTxStatus::Unconfirmed);
        source
            .tx_statuses
            .insert(auth_tx, confirmed_status(FINALIZATION_DEPTH));

        let event = Event::OnchainWalletSynced {
            txids: vec![stale_tx],
            tip_height: 110,
            txs: vec![OnchainSyncedTx {
                txid: stale_tx,
                direction: PaymentDirection::Inbound,
                tx_type: None,
                payment_id: Some(pid),
            }],
        };
        block_on(async {
            wait_scan(&activity).await;
            handle_node_event_with(&KvStore::in_memory(), &activity, &source, &event, 100)
                .await
                .unwrap();
            let entry = activity
                .read_entry(ActivityId::OnchainDeposit(pid))
                .await
                .unwrap()
                .unwrap();
            assert!(entry.finalized);
            assert_eq!(
                entry.kind,
                ActivityKind::OnchainDeposit {
                    amount: Msat(50_000_000),
                    confirmations: FINALIZATION_DEPTH,
                    in_balance: true,
                    payment_id: pid,
                    status: OnchainActivityStatus::Confirmed,
                    txid: auth_tx,
                }
            );
        });
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "covers Initial, active-record check, retry, and Settled guards in one test"
    )]
    fn ln_send_never_downgrades_from_settled_and_allows_retry_after_failed() {
        let (_, _, activity) = make_store();
        let hash = PaymentHash([22; 32]);
        let pid = PaymentId(hash.0);
        let mut source = MockSource::default();
        source.payment_records.insert(
            pid,
            Ok(Some(payment_record(
                pid,
                PaymentKind::Bolt11 {
                    hash,
                    preimage: None,
                    secret: None,
                    counterparty_skimmed_fee_msat: None,
                },
                Some(20_000),
                Some(500),
                PaymentDirection::Outbound,
                PaymentStatus::Succeeded,
            ))),
        );
        block_on(async {
            wait_scan(&activity).await;
            record_ln_send_pending(
                &activity,
                PaymentId(hash.0),
                Some(hash),
                Msat(20_000),
                LnSendPendingMode::Initial,
                10,
            )
            .await
            .unwrap();
            record_ln_send_failed(
                &activity,
                PaymentId(hash.0),
                Some(hash),
                Some(Msat(20_000)),
                Some(PaymentFailureReason::RouteNotFound),
                11,
            )
            .await
            .unwrap();
            let failed = activity
                .read_entry(ActivityId::LnSend(PaymentId(hash.0)))
                .await
                .unwrap()
                .unwrap();
            assert!(!failed.finalized);
            assert_eq!(failed.net_delta().unwrap(), Priced::Known(SignedMsat::ZERO));

            record_ln_send_pending(
                &activity,
                PaymentId(hash.0),
                Some(hash),
                Msat(20_000),
                LnSendPendingMode::Initial,
                12,
            )
            .await
            .unwrap();
            let still_failed = activity
                .read_entry(ActivityId::LnSend(PaymentId(hash.0)))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(still_failed.status(), ActivityStatus::Failed);

            record_ln_send_pending(
                &activity,
                PaymentId(hash.0),
                Some(hash),
                Msat(20_000),
                LnSendPendingMode::AllowRetryOfFailed,
                12,
            )
            .await
            .unwrap();
            let retried = activity
                .read_entry(ActivityId::LnSend(PaymentId(hash.0)))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(retried.status(), ActivityStatus::Pending);

            let ok_event = Event::PaymentSuccessful {
                payment_id: pid,
                payment_hash: hash,
                payment_preimage: None,
                fee_paid_msat: Some(500),
                bolt12_invoice: None,
            };
            handle_node_event_with(&KvStore::in_memory(), &activity, &source, &ok_event, 13)
                .await
                .unwrap();

            record_ln_send_pending(
                &activity,
                PaymentId(hash.0),
                Some(hash),
                Msat(20_000),
                LnSendPendingMode::AllowRetryOfFailed,
                14,
            )
            .await
            .unwrap();
            record_ln_send_failed(
                &activity,
                PaymentId(hash.0),
                Some(hash),
                Some(Msat(20_000)),
                Some(PaymentFailureReason::RetriesExhausted),
                15,
            )
            .await
            .unwrap();
            let settled = activity
                .read_entry(ActivityId::LnSend(PaymentId(hash.0)))
                .await
                .unwrap()
                .unwrap();
            assert!(settled.finalized);
            assert_eq!(
                settled.net_delta().unwrap(),
                Priced::Known(SignedMsat(-20_500))
            );
        });
    }

    #[test]
    fn a_stale_payment_failure_leaves_an_in_flight_retry_pending() {
        let (_, _, activity) = make_store();
        let hash = PaymentHash([61; 32]);
        let pid = PaymentId(hash.0);
        let mut source = MockSource::default();
        source.payment_records.insert(
            pid,
            Ok(Some(payment_record(
                pid,
                ln_send_kind(hash),
                Some(20_000),
                None,
                PaymentDirection::Outbound,
                PaymentStatus::Pending,
            ))),
        );
        block_on(async {
            wait_scan(&activity).await;
            record_ln_send_pending(
                &activity,
                PaymentId(hash.0),
                Some(hash),
                Msat(20_000),
                LnSendPendingMode::Initial,
                10,
            )
            .await
            .unwrap();
            handle_node_event_with(
                &KvStore::in_memory(),
                &activity,
                &source,
                &ln_send_failed_event(hash),
                11,
            )
            .await
            .unwrap();
            let entry = activity
                .read_entry(ActivityId::LnSend(PaymentId(hash.0)))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(entry.status(), ActivityStatus::Pending);
            assert!(!entry.finalized);
            let live = activity.index_snapshot().await.live_count;
            assert_eq!(live, 1);
        });
    }

    fn ln_send_record(hash: PaymentHash, status: PaymentStatus) -> PaymentRecord {
        let mut record = payment_record(
            PaymentId(hash.0),
            ln_send_kind(hash),
            Some(20_000),
            None,
            PaymentDirection::Outbound,
            status,
        );
        if status == PaymentStatus::Failed {
            record.failure = Some(FailureProvenance::Recorded(Some(
                PaymentFailureReason::RetriesExhausted,
            )));
        }
        record
    }

    async fn ln_send_row(
        activity: &ActivityStore,
        hash: PaymentHash,
    ) -> Option<(
        LnSendActivityStatus,
        Option<SendFailure>,
        Msat,
        Option<Msat>,
    )> {
        activity
            .read_entry(ActivityId::LnSend(PaymentId(hash.0)))
            .await
            .unwrap()
            .map(|entry| match entry.kind {
                ActivityKind::LnSend {
                    amount,
                    failure,
                    fee,
                    status,
                    ..
                } => (status, failure, amount, fee),
                other => panic!("not a send: {other:?}"),
            })
    }

    #[test]
    fn a_send_keyed_by_its_id_learns_its_hash_and_keeps_it() {
        let (_, _, activity) = make_store();
        let payment_id = PaymentId([0x71; 32]);
        let hash = PaymentHash([0x72; 32]);
        let id = ActivityId::LnSend(payment_id);
        let source = MockSource::default();
        let failed = |payment_hash| Event::PaymentFailed {
            payment_id,
            payment_hash,
            reason: Some(PaymentFailureReason::InvoiceRequestExpired),
        };
        let succeeded = Event::PaymentSuccessful {
            payment_id,
            payment_hash: hash,
            payment_preimage: None,
            fee_paid_msat: Some(5),
            bolt12_invoice: None,
        };
        block_on(async {
            wait_scan(&activity).await;
            record_ln_send_pending(
                &activity,
                payment_id,
                None,
                Msat(20_000),
                LnSendPendingMode::Initial,
                10,
            )
            .await
            .unwrap();
            for (event, status, expected) in [
                (failed(None), LnSendActivityStatus::Failed, None),
                (failed(Some(hash)), LnSendActivityStatus::Failed, Some(hash)),
                (failed(None), LnSendActivityStatus::Failed, Some(hash)),
                (succeeded, LnSendActivityStatus::Settled, Some(hash)),
            ] {
                handle_node_event_with(&KvStore::in_memory(), &activity, &source, &event, 11)
                    .await
                    .unwrap();
                let entry = activity.read_entry(id).await.unwrap().unwrap();
                assert!(
                    matches!(
                        entry.kind,
                        ActivityKind::LnSend { payment_hash, payment_id: found, status: now, .. }
                            if (payment_hash, found, now) == (expected, payment_id, status)
                    ),
                    "{event:?}: {entry:?}"
                );
            }
            assert_eq!(
                activity
                    .read_entry(ActivityId::LnSend(PaymentId(hash.0)))
                    .await
                    .unwrap(),
                None
            );
        });
    }

    #[test]
    fn a_pending_send_is_joined_by_its_id_and_shows_the_hash_its_record_has() {
        let payment_id = PaymentId([0x73; 32]);
        let hash = PaymentHash([0x74; 32]);
        let mut source = MockSource::default();
        source.payment_records.insert(
            payment_id,
            Ok(Some(payment_record(
                payment_id,
                ln_send_kind(hash),
                Some(20_000),
                None,
                PaymentDirection::Outbound,
                PaymentStatus::Pending,
            ))),
        );
        let entry = ActivityEntry {
            created_at_secs: 1,
            finalized: false,
            kind: ActivityKind::LnSend {
                amount: Msat(20_000),
                failure: None,
                fee: None,
                payment_hash: None,
                payment_id,
                status: LnSendActivityStatus::Pending,
            },
        };
        let snapshot = SnapshotSource(snapshot_for_page(&source, std::slice::from_ref(&entry)));
        let mut entries = [ActivityPageEntry::Entry(entry)];
        join_live_entries(&mut entries, &snapshot, &BTreeMap::new());
        assert!(
            matches!(
                &entries[0],
                ActivityPageEntry::Entry(ActivityEntry {
                    kind: ActivityKind::LnSend {
                        payment_hash: Some(found),
                        status: LnSendActivityStatus::Pending,
                        ..
                    },
                    ..
                }) if *found == hash
            ),
            "{entries:?}"
        );
    }

    #[test]
    fn the_write_after_a_hand_over_follows_the_payment_record() {
        use LnSendActivityStatus::{Failed, Pending};

        let hash = PaymentHash([62; 32]);
        let earlier = SendFailure::from(Some(PaymentFailureReason::RouteNotFound));
        let later = SendFailure::from(Some(PaymentFailureReason::RetriesExhausted));
        let on_file = Some((Failed, Some(earlier), Msat(20_000), None));
        for (had_row, status, expected) in [
            (
                true,
                Some(PaymentStatus::Failed),
                Some((Failed, Some(later), Msat(20_000), None)),
            ),
            (
                true,
                Some(PaymentStatus::Pending),
                Some((Pending, None, Msat(20_000), None)),
            ),
            (true, Some(PaymentStatus::Succeeded), on_file),
            (true, None, on_file),
            (
                false,
                Some(PaymentStatus::Failed),
                Some((Failed, Some(later), Msat(20_000), None)),
            ),
            (
                false,
                Some(PaymentStatus::Pending),
                Some((Pending, None, Msat(20_000), None)),
            ),
            (false, Some(PaymentStatus::Succeeded), None),
            (false, None, Some((Pending, None, Msat(20_000), None))),
        ] {
            let (_, _, activity) = make_store();
            block_on(async {
                wait_scan(&activity).await;
                if had_row {
                    record_ln_send_failed(
                        &activity,
                        PaymentId(hash.0),
                        Some(hash),
                        Some(Msat(20_000)),
                        Some(PaymentFailureReason::RouteNotFound),
                        10,
                    )
                    .await
                    .unwrap();
                }
                let record = status.map(|status| ln_send_record(hash, status));
                record_ln_send_after_handover(
                    &activity,
                    PaymentId(hash.0),
                    Some(hash),
                    Msat(20_000),
                    record.as_ref(),
                    11,
                )
                .await
                .unwrap();
                assert_eq!(
                    ln_send_row(&activity, hash).await,
                    expected,
                    "row on file: {had_row}, record: {status:?}"
                );
            });
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum Writer {
        Event,
        Sender,
    }

    /// One writer of a send's row, which reads `store` under the lock and then waits for `gate`.
    async fn write_ln_send(
        writer: Writer,
        activity: &ActivityStore,
        event: &Event,
        hash: PaymentHash,
        store: &Cell<PaymentStatus>,
        reads: &Cell<u32>,
        gate: Option<tokio::sync::oneshot::Receiver<()>>,
    ) {
        let read = || {
            reads.set(reads.get() + 1);
            ln_send_record(hash, store.get())
        };
        let wait = async || {
            if let Some(gate) = gate {
                gate.await.unwrap();
            }
        };
        match writer {
            Writer::Event => handle_ln_send_event_locked(
                &KvStore::from_store(
                    tender_ldk_engine::lightning::util::persist::PaginatedKVStoreSyncWrapper(
                        Arc::new(crate::kv::Memory::default()),
                    ),
                ),
                activity,
                event,
                20,
                || async {
                    let mut source = MockSource::default();
                    source
                        .payment_records
                        .insert(PaymentId(hash.0), Ok(Some(read())));
                    wait().await;
                    Ok(source)
                },
            )
            .await
            .unwrap(),
            Writer::Sender => {
                record_ln_send_handed_over_locked(
                    activity,
                    PaymentId(hash.0),
                    Some(hash),
                    Msat(20_000),
                    20,
                    || async {
                        let record = read();
                        wait().await;
                        Some(record)
                    },
                )
                .await
                .unwrap();
            }
        }
    }

    #[test]
    fn a_send_and_its_events_leave_the_row_as_the_payment_store_has_it() {
        use PaymentStatus::{Failed, Pending, Succeeded};

        let hash = PaymentHash([64; 32]);
        let failed_event = ln_send_failed_event(hash);
        let succeeded_event = ln_send_succeeded_event(hash);
        // The first writer reads the store as `before`; it is `after` once the other one reads.
        for (first, second, event, before, after) in [
            (
                Writer::Event,
                Writer::Sender,
                &failed_event,
                Failed,
                Pending,
            ),
            (
                Writer::Sender,
                Writer::Event,
                &failed_event,
                Pending,
                Pending,
            ),
            (Writer::Event, Writer::Sender, &failed_event, Failed, Failed),
            (Writer::Sender, Writer::Event, &failed_event, Failed, Failed),
            (
                Writer::Sender,
                Writer::Event,
                &succeeded_event,
                Pending,
                Succeeded,
            ),
            (
                Writer::Event,
                Writer::Sender,
                &succeeded_event,
                Succeeded,
                Succeeded,
            ),
        ] {
            let (_, _, activity) = make_store();
            let store = Cell::new(before);
            let reads = Cell::new(0);
            block_on(async {
                wait_scan(&activity).await;
                record_ln_send_failed(
                    &activity,
                    PaymentId(hash.0),
                    Some(hash),
                    Some(Msat(20_000)),
                    None,
                    10,
                )
                .await
                .unwrap();
                let (release, gate) = tokio::sync::oneshot::channel();
                tokio::join!(
                    biased;
                    write_ln_send(first, &activity, event, hash, &store, &reads, Some(gate)),
                    async {
                        store.set(after);
                        write_ln_send(second, &activity, event, hash, &store, &reads, None).await;
                    },
                    async {
                        assert_eq!(reads.get(), 1, "the second writer read under the first");
                        release.send(()).unwrap();
                    },
                );
                assert_eq!(reads.get(), 2);
                let expected = match after {
                    Failed => (
                        LnSendActivityStatus::Failed,
                        Some(SendFailure::from(Some(
                            PaymentFailureReason::RetriesExhausted,
                        ))),
                        Msat(20_000),
                        None,
                    ),
                    Pending => (LnSendActivityStatus::Pending, None, Msat(20_000), None),
                    Succeeded => (
                        LnSendActivityStatus::Settled,
                        None,
                        Msat(20_000),
                        Some(Msat(500)),
                    ),
                };
                assert_eq!(
                    ln_send_row(&activity, hash).await,
                    Some(expected),
                    "{first:?} first, {before:?} then {after:?}"
                );
                if after == Succeeded {
                    fold_settled_row(&activity, hash).await;
                    // A sender arriving after the settled row was folded must not resurrect it.
                    write_ln_send(Writer::Sender, &activity, event, hash, &store, &reads, None)
                        .await;
                    assert_eq!(ln_send_row(&activity, hash).await, None);
                }
            });
        }
    }

    async fn fold_settled_row(activity: &ActivityStore, hash: PaymentHash) {
        for byte in 0..50_u8 {
            record_ln_receive(
                activity,
                PaymentId([100 + byte; 32]),
                PaymentHash([150 + byte; 32]),
                1_000,
                Msat(0),
                true,
                30 + u64::from(byte),
            )
            .await
            .unwrap();
        }
        activity
            .run_checkpoint_step(MaxActivityEntries::new(50).unwrap(), 100)
            .await
            .unwrap();
        assert_eq!(ln_send_row(activity, hash).await, None);
    }

    #[test]
    fn an_older_handover_keeps_the_retrys_amount() {
        let hash = PaymentHash([65; 32]);
        let retry_amount = Msat(35_000);
        let stale_amount = Msat(10_000);
        let retry_reason = PaymentFailureReason::RetriesExhausted;

        let retry_record = |status| {
            let mut record = payment_record(
                PaymentId(hash.0),
                ln_send_kind(hash),
                Some(retry_amount.0),
                None,
                PaymentDirection::Outbound,
                status,
            );
            if status == PaymentStatus::Failed {
                record.failure = Some(FailureProvenance::Recorded(Some(retry_reason)));
            }
            record
        };

        for (retry_status, stale_sees_record, expected_status, expected_failure) in [
            (
                PaymentStatus::Pending,
                true,
                LnSendActivityStatus::Pending,
                None,
            ),
            (
                PaymentStatus::Failed,
                true,
                LnSendActivityStatus::Failed,
                Some(SendFailure::from(Some(retry_reason))),
            ),
            (
                PaymentStatus::Pending,
                false,
                LnSendActivityStatus::Pending,
                None,
            ),
        ] {
            let (_, _, activity) = make_store();
            block_on(async {
                wait_scan(&activity).await;
                let record = retry_record(retry_status);
                record_ln_send_after_handover(
                    &activity,
                    PaymentId(hash.0),
                    Some(hash),
                    retry_amount,
                    Some(&record),
                    20,
                )
                .await
                .unwrap();
                record_ln_send_after_handover(
                    &activity,
                    PaymentId(hash.0),
                    Some(hash),
                    stale_amount,
                    stale_sees_record.then_some(&record),
                    10,
                )
                .await
                .unwrap();
                assert_eq!(
                    ln_send_row(&activity, hash).await,
                    Some((expected_status, expected_failure, retry_amount, None)),
                    "retry_status={retry_status:?}, stale_sees_record={stale_sees_record}"
                );
            });
        }
    }

    fn ln_send_kind(hash: PaymentHash) -> PaymentKind {
        PaymentKind::Bolt11 {
            hash,
            preimage: None,
            secret: None,
            counterparty_skimmed_fee_msat: None,
        }
    }

    fn ln_send_failed_event(hash: PaymentHash) -> Event {
        Event::PaymentFailed {
            payment_id: PaymentId(hash.0),
            payment_hash: Some(hash),
            reason: Some(PaymentFailureReason::RouteNotFound),
        }
    }

    fn ln_send_succeeded_event(hash: PaymentHash) -> Event {
        Event::PaymentSuccessful {
            payment_id: PaymentId(hash.0),
            payment_hash: hash,
            payment_preimage: None,
            fee_paid_msat: Some(500),
            bolt12_invoice: None,
        }
    }

    fn swept(channel: u8, spending: u8, amount_satoshis: u64) -> PendingSweepBalance {
        PendingSweepBalance::AwaitingThresholdConfirmations {
            channel_id: Some(ChannelId([channel; 32])),
            latest_spending_txid: txid(spending),
            confirmation_hash: BlockHash::all_zeros(),
            confirmation_height: 100,
            amount_satoshis,
        }
    }

    #[test]
    fn a_batch_sweep_matches_a_replaced_spend_only_when_the_amounts_add_up() {
        let channels = [ChannelId([1; 32]), ChannelId([2; 32])];
        let inputs = |sweeps: &[PendingSweepBalance]| {
            batch_sweep_inputs(sweeps, txid(70), &channels, Sat(1_000), Sat(9_000))
        };
        let input = |channel: u8, amount| BatchSweepInput {
            channel_id: ChannelId([channel; 32]),
            amount: Sat(amount),
        };
        // The sweeper names a fee bump that lost as channel 2's latest spend.
        assert_eq!(
            inputs(&[swept(1, 70, 4_000), swept(2, 71, 6_000)]),
            Some(vec![input(1, 4_000), input(2, 6_000)])
        );
        // Channel 2's entry is some other sweep's.
        assert_eq!(inputs(&[swept(1, 70, 4_000), swept(2, 71, 6_001)]), None);
        // Only channel 1 is listed.
        assert_eq!(inputs(&[swept(1, 70, 10_000)]), None);
        // One of channel 1's two outputs names a lost bump, so those naming the sweep cover both
        // channels but not the amounts.
        assert_eq!(
            inputs(&[
                swept(1, 70, 1_000),
                swept(1, 71, 3_000),
                swept(2, 70, 6_000)
            ]),
            Some(vec![input(1, 1_000), input(1, 3_000), input(2, 6_000)])
        );
    }

    #[test]
    fn a_batch_sweep_is_attached_whole_or_not_at_all_and_once() {
        let (_, _, activity) = make_store();
        let tx = txid(70);
        let (a, b) = (ChannelId([1; 32]), ChannelId([2; 32]));
        let event = Event::OnchainWalletSynced {
            txids: vec![tx],
            tip_height: 110,
            txs: vec![OnchainSyncedTx {
                txid: tx,
                direction: PaymentDirection::Inbound,
                tx_type: Some(TransactionType::Sweep {
                    channels: [a, b]
                        .map(|channel_id| LdkChannel {
                            counterparty_node_id: peer(),
                            channel_id,
                        })
                        .to_vec(),
                }),
                payment_id: None,
            }],
        };
        let source = |sweeps: Vec<PendingSweepBalance>, fee_sats| {
            let mut source = MockSource {
                best_height: 110,
                balances: Some(BalanceDetails {
                    pending_balances_from_channel_closures: sweeps,
                    ..empty_balances()
                }),
                ..MockSource::default()
            };
            source
                .tx_statuses
                .insert(tx, confirmed_status(FINALIZATION_DEPTH));
            source.tx_deltas.insert(tx, delta(0, 9_000, fee_sats, true));
            source
        };
        let claimed = |channel_id| {
            let entry = block_on(activity.read_entry(ActivityId::ChannelClose(channel_id)));
            entry.unwrap().map(|entry| match entry.kind {
                ActivityKind::ChannelClose { claimed, fee, .. } => (claimed, fee),
                other => panic!("not a close: {other:?}"),
            })
        };
        let hear = |source: &MockSource| {
            block_on(handle_node_event_with(
                &KvStore::in_memory(),
                &activity,
                source,
                &event,
                100,
            ))
            .unwrap();
        };
        block_on(wait_scan(&activity));

        hear(&source(vec![swept(1, 70, 10_000)], Some(1_000)));
        hear(&source(
            vec![swept(1, 70, 4_000), swept(2, 70, 6_000)],
            None,
        ));
        assert_eq!((claimed(a), claimed(b)), (None, None));

        hear(&source(
            vec![swept(1, 70, 4_000), swept(2, 70, 6_000)],
            Some(1_000),
        ));
        let attached = (claimed(a), claimed(b));
        assert_eq!(
            attached,
            (
                Some((SignedMsat(3_600_000), Some(Msat(400_000)))),
                Some((SignedMsat(5_400_000), Some(Msat(600_000)))),
            )
        );

        hear(&source(
            vec![swept(1, 70, 1_000), swept(2, 70, 9_000)],
            Some(1_000),
        ));
        assert_eq!((claimed(a), claimed(b)), attached);
    }

    #[test]
    fn a_replay_fills_in_a_sweeps_missing_fee_and_keeps_a_known_one() {
        let (_, _, activity) = make_store();
        let tx = txid(71);
        let channel_id = ChannelId([1; 32]);
        let event = Event::OnchainWalletSynced {
            txids: vec![tx],
            tip_height: 110,
            txs: vec![OnchainSyncedTx {
                txid: tx,
                direction: PaymentDirection::Inbound,
                tx_type: Some(TransactionType::Sweep {
                    channels: vec![LdkChannel {
                        counterparty_node_id: peer(),
                        channel_id,
                    }],
                }),
                payment_id: None,
            }],
        };
        block_on(wait_scan(&activity));

        for (fee_sats, attached) in [
            (None, None),
            (Some(1_000), Some(Msat(1_000_000))),
            (Some(2_000), Some(Msat(1_000_000))),
        ] {
            let mut source = MockSource {
                best_height: 110,
                ..MockSource::default()
            };
            source
                .tx_statuses
                .insert(tx, confirmed_status(FINALIZATION_DEPTH));
            source.tx_deltas.insert(tx, delta(0, 9_000, fee_sats, true));
            block_on(handle_node_event_with(
                &KvStore::in_memory(),
                &activity,
                &source,
                &event,
                100,
            ))
            .unwrap();
            let entry = block_on(activity.read_entry(ActivityId::ChannelClose(channel_id)));
            let kind = entry.unwrap().unwrap().kind;
            assert!(
                matches!(kind, ActivityKind::ChannelClose { fee, .. } if fee == attached),
                "{fee_sats:?}: {kind:?}"
            );
        }
    }

    #[test]
    fn a_splice_in_keeps_the_wallets_own_fee_over_the_transactions() {
        let (_, _, activity) = make_store();
        let tx = txid(63);
        let id = ActivityId::SpliceIn(UserSpliceId(63));
        let whole_tx = delta(0, 0, Some(900), true);
        let mut source = MockSource {
            best_height: 100,
            ..MockSource::default()
        };
        source.tx_deltas.insert(tx, whole_tx);
        source.tx_statuses.insert(tx, OnchainTxStatus::Unconfirmed);
        let fee_of = |entry: &ActivityEntry| match entry.kind {
            ActivityKind::SpliceIn { fee, .. } => fee,
            ref other => panic!("not a splice-in: {other:?}"),
        };

        block_on(async {
            wait_scan(&activity).await;
            record_splice_in_signed(
                &activity,
                LdkUserSpliceId(63),
                Some(RecordedContribution {
                    added: Sat(49_565),
                    fee: Sat(435),
                }),
                tx,
                Some(OnchainTxStatus::Unconfirmed),
                Some(whole_tx),
                100,
                SpliceInRowUpdate::UpsertUnfinalized,
                10,
            )
            .await
            .unwrap();
            let signed = activity.read_entry(id).await.unwrap().unwrap();
            assert_eq!(fee_of(&signed), Msat::from(Sat(435)));

            let synced = Event::OnchainWalletSynced {
                txids: vec![tx],
                tip_height: 100,
                txs: Vec::new(),
            };
            handle_node_event_with(&KvStore::in_memory(), &activity, &source, &synced, 11)
                .await
                .unwrap();
            let after_sync = activity.read_entry(id).await.unwrap().unwrap();
            assert_eq!(fee_of(&after_sync), Msat::from(Sat(435)));

            let mut page = [ActivityPageEntry::Entry(after_sync)];
            join_live_entries(&mut page, &source, &BTreeMap::new());
            let [ActivityPageEntry::Entry(joined)] = &page else {
                panic!("the page holds the entry");
            };
            assert_eq!(fee_of(joined), Msat::from(Sat(435)));
        });
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "walks one send through self-send, eviction, bump and splice-out"
    )]
    fn onchain_send_tracks_self_send_splice_out_eviction_and_rbf_bump() {
        let addr = "bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080";
        let id = OnchainSendId([33; 32]);
        let tx1 = txid(3);
        let tx2 = txid(4);

        let direct = direct_send(addr, tx1, 50_000, 1_000);
        let mut self_view = SendView::default();
        self_view
            .direct
            .tx_statuses
            .insert(tx1, confirmed_status(6));
        self_view
            .tx_deltas
            .insert(tx1, delta(51_000, 50_000, Some(1_000), true));
        let self_entry = project_onchain_send(
            id,
            &direct,
            &self_view,
            OnchainSendFinalization::Allow,
            None,
            100,
        );
        assert!(self_entry.finalized);
        assert_eq!(
            self_entry.net_delta().unwrap(),
            Priced::Known(SignedMsat(-1_000_000))
        );

        let mut evicted_view = SendView::default();
        evicted_view
            .direct
            .tx_statuses
            .insert(tx1, OnchainTxStatus::Unconfirmed);
        evicted_view
            .tx_deltas
            .insert(tx1, delta(51_000, 0, Some(1_000), false));
        let evicted_entry = project_onchain_send(
            id,
            &direct,
            &evicted_view,
            OnchainSendFinalization::Allow,
            None,
            101,
        );
        assert!(!evicted_entry.finalized);
        assert_eq!(
            evicted_entry.net_delta().unwrap(),
            Priced::Known(SignedMsat::ZERO)
        );

        let mut bumped = direct.clone();
        if let Recorded::Signed(ref mut s) = bumped.recorded {
            s.pending_direct_bump = Some(1);
        }
        bumped = bumped.with_prepared(tender_ldk_engine::PreparedOnchainTx {
            txid: tx2,
            amount_sats: 50_000,
            fee_sats: 2_500,
            feerate_sat_per_kwu: 1_000,
        });
        let mut bumped_view = SendView::default();
        bumped_view
            .direct
            .tx_statuses
            .insert(tx2, confirmed_status(6));
        bumped_view
            .tx_deltas
            .insert(tx2, delta(52_500, 0, Some(2_500), true));
        let bumped_entry = project_onchain_send(
            id,
            &bumped,
            &bumped_view,
            OnchainSendFinalization::Allow,
            Some(100),
            102,
        );
        assert_eq!(bumped_entry.created_at_secs, 100);
        assert_eq!(
            bumped_entry.net_delta().unwrap(),
            Priced::Known(SignedMsat(-52_500_000))
        );

        let uid = tender_ldk_engine::UserSpliceId(77);
        let splice_send = OnchainSend {
            attempt: Attempt {
                kind: AttemptKind::SpliceOut(uid),
                ..direct.attempt
            },
            recorded: Recorded::Signed(SignedRecord::one(SignedVersion {
                txid: tx1,
                cost: Some(tender_core::onchain_send::Cost {
                    fee: Sat(1_500),
                    rate: FeeRate::from_sat_per_kwu(500),
                }),
            })),
            ..direct
        };
        let splice_view = SendView {
            direct: DirectView::default(),
            splices: Splices::default(),
            tx_deltas: std::collections::HashMap::from([(
                tx1,
                delta(0, 50_000, Some(1_500), false),
            )]),
        };
        let splice_self = project_onchain_send(
            id,
            &splice_send,
            &splice_view,
            OnchainSendFinalization::Allow,
            None,
            103,
        );
        assert_eq!(
            splice_self.net_delta().unwrap(),
            Priced::Known(SignedMsat(-1_500_000))
        );
        let _ = PreparedState::Absent;
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "exercises splice-in and anchor-bump lifecycles including anomalies in one test"
    )]
    fn splice_in_and_anchor_bump_lifecycles_and_anomalous_deltas() {
        let (_, _, activity) = make_store();
        let uid = tender_ldk_engine::UserSpliceId(88);
        let si_tx = txid(5);
        let ab_tx = txid(6);
        let ab_evicted = txid(7);
        let ab_anom = txid(8);
        let ch = ChannelId([44; 32]);

        let mut source = MockSource {
            best_height: 110,
            ..MockSource::default()
        };
        source
            .tx_deltas
            .insert(ab_tx, delta(10_000, 8_000, Some(2_000), true));
        source.tx_statuses.insert(ab_tx, confirmed_status(6));
        source
            .tx_deltas
            .insert(ab_evicted, delta(10_000, 8_000, Some(2_000), false));
        source
            .tx_statuses
            .insert(ab_evicted, OnchainTxStatus::Unconfirmed);
        source
            .tx_deltas
            .insert(ab_anom, delta(5_000, 6_000, None, true));
        source.tx_statuses.insert(ab_anom, confirmed_status(6));

        block_on(async {
            wait_scan(&activity).await;
            record_splice_in_signed(
                &activity,
                uid,
                Some(RecordedContribution {
                    added: Sat(40_000),
                    fee: Sat(1_200),
                }),
                si_tx,
                Some(confirmed_status(1)),
                Some(delta(41_200, 0, Some(1_100), true)),
                105,
                SpliceInRowUpdate::UpsertUnfinalized,
                200,
            )
            .await
            .unwrap();
            let si = activity
                .read_entry(ActivityId::SpliceIn(UserSpliceId(uid.0)))
                .await
                .unwrap()
                .unwrap();
            assert!(!si.finalized);
            assert_eq!(
                si.net_delta().unwrap(),
                Priced::Known(SignedMsat(-1_200_000))
            );

            let uid_fail = tender_ldk_engine::UserSpliceId(89);
            record_splice_in_failed(
                &activity,
                uid_fail,
                Some(RecordedContribution {
                    added: Sat(30_000),
                    fee: Sat(900),
                }),
                None,
                splice_discard_status(SpliceDiscardReason::Abandoned),
                201,
            )
            .await
            .unwrap();
            let si_fail = activity
                .read_entry(ActivityId::SpliceIn(UserSpliceId(uid_fail.0)))
                .await
                .unwrap()
                .unwrap();
            assert!(si_fail.finalized);
            assert_eq!(
                si_fail.net_delta().unwrap(),
                Priced::Known(SignedMsat::ZERO)
            );

            let sync = Event::OnchainWalletSynced {
                txids: vec![ab_tx, ab_evicted, ab_anom],
                tip_height: 110,
                txs: [ab_tx, ab_evicted, ab_anom]
                    .into_iter()
                    .map(|txid| OnchainSyncedTx {
                        txid,
                        direction: PaymentDirection::Outbound,
                        tx_type: Some(TransactionType::AnchorBump {
                            counterparty_node_id: peer(),
                            channel_id: ch,
                        }),
                        payment_id: None,
                    })
                    .collect(),
            };
            handle_node_event_with(&KvStore::in_memory(), &activity, &source, &sync, 202)
                .await
                .unwrap();

            let ok_ab = activity
                .read_entry(ActivityId::AnchorBump(ab_tx))
                .await
                .unwrap()
                .unwrap();
            assert!(ok_ab.finalized);
            assert_eq!(
                ok_ab.net_delta().unwrap(),
                Priced::Known(SignedMsat(-2_000_000))
            );
            let ev_ab = activity
                .read_entry(ActivityId::AnchorBump(ab_evicted))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(ev_ab.net_delta().unwrap(), Priced::Known(SignedMsat::ZERO));
            let anom_ab = activity
                .read_entry(ActivityId::AnchorBump(ab_anom))
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(
                anom_ab.kind,
                ActivityKind::AnchorBump { fee: None, .. }
            ));
            assert_eq!(
                anom_ab.net_delta().unwrap(),
                Priced::Known(SignedMsat::ZERO)
            );
        });
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "exercises coop, force, zero-skip, dust depth, batch sweep, and late sweep close paths"
    )]
    fn channel_close_coop_vs_force_zero_skip_dust_depth_batch_sweep_and_late_sweep() {
        let (_, _, activity) = make_store();
        let coop_ch = ChannelId([1; 32]);
        let force_ch = ChannelId([2; 32]);
        let zero_ch = ChannelId([3; 32]);
        let dust_ch = ChannelId([4; 32]);
        let batch_a = ChannelId([5; 32]);
        let batch_b = ChannelId([6; 32]);
        let coop_tx = txid(10);
        let dust_tx = txid(11);
        let late_tx = txid(12);
        let batch_tx = txid(13);

        let mut source = MockSource {
            best_height: 110,
            ..MockSource::default()
        };
        source
            .tx_statuses
            .insert(coop_tx, confirmed_status(FINALIZATION_DEPTH));
        source
            .tx_deltas
            .insert(coop_tx, delta(0, 95_000, None, true));
        source.tx_statuses.insert(dust_tx, confirmed_status(2));
        source
            .tx_statuses
            .insert(late_tx, confirmed_status(FINALIZATION_DEPTH));
        source
            .tx_deltas
            .insert(late_tx, delta(0, 5_000, Some(300), true));
        source
            .tx_statuses
            .insert(batch_tx, confirmed_status(FINALIZATION_DEPTH));
        source
            .tx_deltas
            .insert(batch_tx, delta(0, 8_999, Some(1_001), true));

        block_on(async {
            wait_scan(&activity).await;

            handle_node_event_with(
                &KvStore::in_memory(),
                &activity,
                &source,
                &Event::ChannelClosed {
                    channel_id: zero_ch,
                    user_channel_id: UserChannelId(1),
                    counterparty_node_id: peer(),
                    reason: Some(ClosureReason::LocallyInitiatedCooperativeClosure),
                    last_local_balance_msat: Some(0),
                    channel_funding_txo: Some(OutPoint::new(txid(90), 0)),
                },
                300,
            )
            .await
            .unwrap();
            assert_eq!(
                activity
                    .read_entry(ActivityId::ChannelClose(zero_ch))
                    .await
                    .unwrap(),
                None
            );

            handle_node_event_with(
                &KvStore::in_memory(),
                &activity,
                &source,
                &Event::ChannelClosed {
                    channel_id: coop_ch,
                    user_channel_id: UserChannelId(2),
                    counterparty_node_id: peer(),
                    reason: Some(ClosureReason::LocallyInitiatedCooperativeClosure),
                    last_local_balance_msat: Some(100_000_000),
                    channel_funding_txo: Some(OutPoint::new(txid(91), 0)),
                },
                301,
            )
            .await
            .unwrap();
            handle_node_event_with(
                &KvStore::in_memory(),
                &activity,
                &source,
                &Event::OnchainWalletSynced {
                    txids: vec![coop_tx],
                    tip_height: 110,
                    txs: vec![OnchainSyncedTx {
                        txid: coop_tx,
                        direction: PaymentDirection::Inbound,
                        tx_type: Some(TransactionType::CooperativeClose {
                            counterparty_node_id: peer(),
                            channel_id: coop_ch,
                        }),
                        payment_id: None,
                    }],
                },
                302,
            )
            .await
            .unwrap();
            let coop_entry = activity
                .read_entry(ActivityId::ChannelClose(coop_ch))
                .await
                .unwrap()
                .unwrap();
            assert!(coop_entry.finalized);
            assert_eq!(
                coop_entry.net_delta().unwrap(),
                Priced::Known(SignedMsat(-5_000_000))
            );
            assert_eq!(
                coop_entry.kind,
                ActivityKind::ChannelClose {
                    channel_id: coop_ch,
                    claimed: SignedMsat(95_000_000),
                    closing_type: ClosingType::Cooperative {
                        channel_balance: Some(Msat(100_000_000)),
                    },
                    fee: Some(Msat(0)),
                    funding_txo: Some(OutPoint::new(txid(91), 0)),
                    status: CloseActivityStatus::Settled,
                    unlock_height: None,
                }
            );

            handle_node_event_with(
                &KvStore::in_memory(),
                &activity,
                &source,
                &Event::ChannelClosed {
                    channel_id: force_ch,
                    user_channel_id: UserChannelId(3),
                    counterparty_node_id: peer(),
                    reason: Some(ClosureReason::HolderForceClosed {
                        broadcasted_latest_txn: Some(true),
                        message: String::from("test"),
                    }),
                    last_local_balance_msat: Some(80_000_000),
                    channel_funding_txo: Some(OutPoint::new(txid(92), 0)),
                },
                303,
            )
            .await
            .unwrap();
            let force_entry = activity
                .read_entry(ActivityId::ChannelClose(force_ch))
                .await
                .unwrap()
                .unwrap();
            assert!(!force_entry.finalized);
            assert!(matches!(
                force_entry.kind,
                ActivityKind::ChannelClose {
                    closing_type: ClosingType::LocalForce,
                    ..
                }
            ));

            handle_node_event_with(
                &KvStore::in_memory(),
                &activity,
                &source,
                &Event::ChannelClosed {
                    channel_id: dust_ch,
                    user_channel_id: UserChannelId(4),
                    counterparty_node_id: peer(),
                    reason: Some(ClosureReason::CounterpartyInitiatedCooperativeClosure),
                    last_local_balance_msat: Some(400_000),
                    channel_funding_txo: Some(OutPoint::new(txid(93), 0)),
                },
                304,
            )
            .await
            .unwrap();
            handle_node_event_with(
                &KvStore::in_memory(),
                &activity,
                &source,
                &Event::OnchainWalletSynced {
                    txids: vec![dust_tx],
                    tip_height: 110,
                    txs: vec![OnchainSyncedTx {
                        txid: dust_tx,
                        direction: PaymentDirection::Inbound,
                        tx_type: Some(TransactionType::CooperativeClose {
                            counterparty_node_id: peer(),
                            channel_id: dust_ch,
                        }),
                        payment_id: None,
                    }],
                },
                305,
            )
            .await
            .unwrap();
            let dust_early = activity
                .read_entry(ActivityId::ChannelClose(dust_ch))
                .await
                .unwrap()
                .unwrap();
            assert!(!dust_early.finalized);

            source
                .tx_statuses
                .insert(dust_tx, confirmed_status(FINALIZATION_DEPTH));
            handle_node_event_with(
                &KvStore::in_memory(),
                &activity,
                &source,
                &Event::OnchainWalletSynced {
                    txids: Vec::new(),
                    tip_height: 110,
                    txs: Vec::new(),
                },
                306,
            )
            .await
            .unwrap();
            let dust_final = activity
                .read_entry(ActivityId::ChannelClose(dust_ch))
                .await
                .unwrap()
                .unwrap();
            assert!(dust_final.finalized);

            let before_sum = activity.index_snapshot().await.settled_sum;
            handle_node_event_with(
                &KvStore::in_memory(),
                &activity,
                &source,
                &Event::OnchainWalletSynced {
                    txids: vec![late_tx],
                    tip_height: 110,
                    txs: vec![OnchainSyncedTx {
                        txid: late_tx,
                        direction: PaymentDirection::Inbound,
                        tx_type: Some(TransactionType::Claim {
                            counterparty_node_id: peer(),
                            channel_id: coop_ch,
                        }),
                        payment_id: None,
                    }],
                },
                307,
            )
            .await
            .unwrap();
            let after_sum = activity.index_snapshot().await.settled_sum;
            assert_eq!(after_sum.0 - before_sum.0, 5_000_000);

            let mut batch_source = MockSource {
                best_height: 110,
                balances: Some(BalanceDetails {
                    pending_balances_from_channel_closures: vec![
                        PendingSweepBalance::AwaitingThresholdConfirmations {
                            channel_id: Some(batch_a),
                            latest_spending_txid: batch_tx,
                            confirmation_hash: BlockHash::all_zeros(),
                            confirmation_height: 100,
                            amount_satoshis: 5_000,
                        },
                        PendingSweepBalance::AwaitingThresholdConfirmations {
                            channel_id: Some(batch_b),
                            latest_spending_txid: batch_tx,
                            confirmation_hash: BlockHash::all_zeros(),
                            confirmation_height: 100,
                            amount_satoshis: 5_000,
                        },
                    ],
                    ..empty_balances()
                }),
                ..MockSource::default()
            };
            batch_source
                .tx_statuses
                .insert(batch_tx, confirmed_status(FINALIZATION_DEPTH));
            batch_source
                .tx_deltas
                .insert(batch_tx, delta(0, 8_999, Some(1_001), true));
            handle_node_event_with(
                &KvStore::in_memory(),
                &activity,
                &batch_source,
                &Event::OnchainWalletSynced {
                    txids: vec![batch_tx],
                    tip_height: 110,
                    txs: vec![OnchainSyncedTx {
                        txid: batch_tx,
                        direction: PaymentDirection::Inbound,
                        tx_type: Some(TransactionType::Sweep {
                            channels: vec![
                                LdkChannel {
                                    counterparty_node_id: peer(),
                                    channel_id: batch_a,
                                },
                                LdkChannel {
                                    counterparty_node_id: peer(),
                                    channel_id: batch_b,
                                },
                            ],
                        }),
                        payment_id: None,
                    }],
                },
                308,
            )
            .await
            .unwrap();
            let a = activity
                .read_entry(ActivityId::ChannelClose(batch_a))
                .await
                .unwrap()
                .unwrap();
            let b = activity
                .read_entry(ActivityId::ChannelClose(batch_b))
                .await
                .unwrap()
                .unwrap();
            let (
                ActivityKind::ChannelClose {
                    fee: Some(fee_a), ..
                },
                ActivityKind::ChannelClose {
                    fee: Some(fee_b), ..
                },
            ) = (a.kind, b.kind)
            else {
                panic!("expected channel close fees");
            };
            assert_eq!(fee_a.0 + fee_b.0, 1_001_000);
        });
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "tests replay idempotency plus corrupt entry and corrupt metadata suspension"
    )]
    fn replay_idempotency_and_corrupt_row_or_meta_suspend_reconciliation() {
        let (memory, kv, activity) = make_store();
        let pid = PaymentId([50; 32]);
        let hash = PaymentHash([51; 32]);
        let source = MockSource::default();
        let recv = Event::PaymentReceived {
            payment_id: pid,
            payment_hash: hash,
            amount_msat: 25_000,
            custom_records: Vec::new(),
            claim_id: None,
            counterparty_skimmed_fee_msat: None,
        };
        let corrupt_id = ActivityId::LnReceive(PaymentId([99; 32]));
        let raw_bad = vec![9, 9, 9];
        memory
            .write(
                PRIMARY,
                ACTIVITY_SECONDARY,
                &corrupt_id.to_string(),
                raw_bad.clone(),
            )
            .unwrap();

        block_on(async {
            wait_scan(&activity).await;
            handle_node_event_with(&KvStore::in_memory(), &activity, &source, &recv, 400)
                .await
                .unwrap();
            handle_node_event_with(&KvStore::in_memory(), &activity, &source, &recv, 401)
                .await
                .unwrap();
            assert_eq!(
                memory
                    .read(PRIMARY, ACTIVITY_SECONDARY, &corrupt_id.to_string())
                    .unwrap(),
                raw_bad
            );
            let mut candidate = None;
            let res = activity
                .reconcile_settled_snapshot(
                    SettledReconcileSnapshot {
                        balance_uncounted: false,
                        has_blocking_pending_part: false,
                        has_negotiating_onchain_send: false,
                        has_pending_outbound_htlcs: false,
                        lightning_synced_secs: Some(500),
                        now_secs: 500,
                        onchain_synced_secs: Some(500),
                        settled_balance: Msat(999_000),
                        wallet_started_at_secs: 100,
                    },
                    &mut candidate,
                )
                .await
                .unwrap();
            assert_eq!(
                res,
                SettledReconcileResult::Suspended(
                    tender_core::activity::ReconcileSuspendReason::CorruptRows
                )
            );
            assert!(candidate.is_none());
            let _ = kv;
        });

        let (meta_mem, _, meta_activity) = make_store();
        let bad_meta = vec![7, 7, 7];
        meta_mem
            .write(
                PRIMARY,
                ACTIVITY_META_SECONDARY,
                ACTIVITY_CHECKPOINT_KEY,
                bad_meta.clone(),
            )
            .unwrap();
        block_on(async {
            wait_scan(&meta_activity).await;
            record_ln_receive(&meta_activity, pid, hash, 10_000, Msat(0), true, 500)
                .await
                .unwrap();
            assert_eq!(
                meta_mem
                    .read(PRIMARY, ACTIVITY_META_SECONDARY, ACTIVITY_CHECKPOINT_KEY)
                    .unwrap(),
                bad_meta
            );
            let mut candidate = None;
            let res = meta_activity
                .reconcile_settled_snapshot(
                    SettledReconcileSnapshot {
                        balance_uncounted: false,
                        has_blocking_pending_part: false,
                        has_negotiating_onchain_send: false,
                        has_pending_outbound_htlcs: false,
                        lightning_synced_secs: Some(600),
                        now_secs: 600,
                        onchain_synced_secs: Some(600),
                        settled_balance: Msat(10_000),
                        wallet_started_at_secs: 100,
                    },
                    &mut candidate,
                )
                .await
                .unwrap();
            assert_eq!(
                res,
                SettledReconcileResult::Suspended(
                    tender_core::activity::ReconcileSuspendReason::CorruptRows
                )
            );
        });
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "covers baseline two-sync confirmation, drift reset, and coalescing at 32"
    )]
    fn upgrade_baseline_two_sync_unattributed_reset_and_coalesce_at_32() {
        let (_, _, activity) = make_store();
        let snap = |sync: u64, bal: u64| SettledReconcileSnapshot {
            balance_uncounted: false,
            has_blocking_pending_part: false,
            has_negotiating_onchain_send: false,
            has_pending_outbound_htlcs: false,
            lightning_synced_secs: Some(sync),
            now_secs: sync,
            onchain_synced_secs: Some(sync),
            settled_balance: Msat(bal),
            wallet_started_at_secs: 100,
        };
        block_on(async {
            wait_scan(&activity).await;
            let mut candidate = None;

            let first = activity
                .reconcile_settled_snapshot(snap(200, 110_000), &mut candidate)
                .await
                .unwrap();
            assert_eq!(
                first,
                SettledReconcileResult::AwaitingConfirmation(PendingCandidate {
                    value: SignedMsat(110_000),
                    first_seen_lightning_secs: 200,
                    first_seen_onchain_secs: 200,
                })
            );
            assert_eq!(activity.read_meta().await.unwrap().opening_balance, None);

            let same_ln = activity
                .reconcile_settled_snapshot(
                    SettledReconcileSnapshot {
                        lightning_synced_secs: Some(200),
                        onchain_synced_secs: Some(201),
                        ..snap(201, 110_000)
                    },
                    &mut candidate,
                )
                .await
                .unwrap();
            assert_eq!(
                same_ln,
                SettledReconcileResult::AwaitingConfirmation(PendingCandidate {
                    value: SignedMsat(110_000),
                    first_seen_lightning_secs: 200,
                    first_seen_onchain_secs: 200,
                })
            );
            assert_eq!(activity.read_meta().await.unwrap().opening_balance, None);

            record_ln_receive(
                &activity,
                PaymentId([90; 32]),
                PaymentHash([91; 32]),
                10_000,
                Msat(0),
                true,
                202,
            )
            .await
            .unwrap();
            let shifted = activity
                .reconcile_settled_snapshot(snap(202, 110_000), &mut candidate)
                .await
                .unwrap();
            assert_eq!(
                shifted,
                SettledReconcileResult::AwaitingConfirmation(PendingCandidate {
                    value: SignedMsat(100_000),
                    first_seen_lightning_secs: 202,
                    first_seen_onchain_secs: 202,
                })
            );
            assert_eq!(activity.read_meta().await.unwrap().opening_balance, None);

            let confirmed = activity
                .reconcile_settled_snapshot(snap(203, 110_000), &mut candidate)
                .await
                .unwrap();
            assert_eq!(
                confirmed,
                SettledReconcileResult::OpeningBalanceSet(SignedMsat(100_000))
            );
            assert_eq!(activity.index_snapshot().await.unattributed_count, 0);

            let awaiting = activity
                .reconcile_settled_snapshot(snap(204, 115_000), &mut candidate)
                .await
                .unwrap();
            assert!(matches!(
                awaiting,
                SettledReconcileResult::AwaitingConfirmation(_)
            ));
            let balanced = activity
                .reconcile_settled_snapshot(snap(205, 110_000), &mut candidate)
                .await
                .unwrap();
            assert_eq!(balanced, SettledReconcileResult::Balanced);
            assert!(candidate.is_none());

            let mut expected_balance = 110_000_u64;
            let mut sync = 300_u64;
            for i in 1..=MAX_UNATTRIBUTED_ENTRIES {
                expected_balance += 1_000;
                assert!(matches!(
                    activity
                        .reconcile_settled_snapshot(snap(sync, expected_balance), &mut candidate)
                        .await
                        .unwrap(),
                    SettledReconcileResult::AwaitingConfirmation(_)
                ));
                sync += 1;
                let emitted = activity
                    .reconcile_settled_snapshot(snap(sync, expected_balance), &mut candidate)
                    .await
                    .unwrap();
                sync += 1;
                assert_eq!(
                    emitted,
                    SettledReconcileResult::EmittedUnattributed {
                        delta: SignedMsat(1_000),
                        id: UnattributedId(i as u64),
                    }
                );
            }
            expected_balance += 2_000;
            assert!(matches!(
                activity
                    .reconcile_settled_snapshot(snap(sync, expected_balance), &mut candidate)
                    .await
                    .unwrap(),
                SettledReconcileResult::AwaitingConfirmation(_)
            ));
            sync += 1;
            let coalesced = activity
                .reconcile_settled_snapshot(snap(sync, expected_balance), &mut candidate)
                .await
                .unwrap();
            assert_eq!(
                coalesced,
                SettledReconcileResult::CoalescedUnattributed {
                    delta_adjustment: SignedMsat(2_000),
                    id: UnattributedId(MAX_UNATTRIBUTED_ENTRIES as u64),
                }
            );
            assert_eq!(
                activity.index_snapshot().await.unattributed_count,
                MAX_UNATTRIBUTED_ENTRIES
            );
            let meta = activity.read_meta().await.unwrap();
            let total = meta.opening_balance.unwrap().0
                + meta.checkpoint_balance.0
                + activity.index_snapshot().await.settled_sum.0;
            assert_eq!(total, i128::from(expected_balance));
        });
    }

    #[test]
    fn read_activity_page_joins_only_live_entries_without_mutating_kv() {
        let (_, kv, activity) = make_store();
        let pid_final = PaymentId([61; 32]);
        let pid_live = PaymentId([62; 32]);
        let tx_final = txid(21);
        let tx_live = txid(22);

        let mut source = MockSource {
            best_height: 110,
            ..MockSource::default()
        };
        source.tx_statuses.insert(tx_final, confirmed_status(6));
        source.tx_statuses.insert(tx_live, confirmed_status(3));
        source
            .tx_deltas
            .insert(tx_live, delta(0, 12_000, None, true));

        block_on(async {
            wait_scan(&activity).await;
            activity
                .upsert_entry(ActivityEntry {
                    created_at_secs: 100,
                    finalized: true,
                    kind: ActivityKind::OnchainDeposit {
                        amount: Msat(10_000_000),
                        confirmations: 6,
                        in_balance: true,
                        payment_id: pid_final,
                        status: OnchainActivityStatus::Confirmed,
                        txid: tx_final,
                    },
                })
                .await
                .unwrap();
            activity
                .upsert_entry(ActivityEntry {
                    created_at_secs: 200,
                    finalized: false,
                    kind: ActivityKind::OnchainDeposit {
                        amount: Msat(12_000_000),
                        confirmations: 1,
                        in_balance: false,
                        payment_id: pid_live,
                        status: OnchainActivityStatus::Unconfirmed,
                        txid: tx_live,
                    },
                })
                .await
                .unwrap();

            let mut only_final = vec![ActivityPageEntry::Entry(
                activity
                    .read_entry(ActivityId::OnchainDeposit(pid_final))
                    .await
                    .unwrap()
                    .unwrap(),
            )];
            join_live_entries(&mut only_final, &source, &BTreeMap::new());
            assert_eq!(source.tx_status_calls.get(), 0);
            assert_eq!(source.payment_record_calls.get(), 0);

            let page =
                read_activity_page(&activity, &kv, None, &Handle::current(), |entries, _| {
                    std::future::ready(Ok((snapshot_for_page(&source, &entries), BTreeMap::new())))
                })
                .await
                .unwrap();
            assert_eq!(page.entries.len(), 2);
            let live_on_page = page
                .entries
                .iter()
                .find_map(|item| match item {
                    ActivityPageEntry::Entry(entry)
                        if entry.id() == ActivityId::OnchainDeposit(pid_live) =>
                    {
                        Some(entry)
                    }
                    _ => None,
                })
                .unwrap();
            assert!(matches!(
                live_on_page.kind,
                ActivityKind::OnchainDeposit {
                    confirmations: 3,
                    in_balance: true,
                    status: OnchainActivityStatus::Confirmed,
                    ..
                }
            ));
            let persisted = activity
                .read_entry(ActivityId::OnchainDeposit(pid_live))
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(
                persisted.kind,
                ActivityKind::OnchainDeposit {
                    confirmations: 1,
                    in_balance: false,
                    status: OnchainActivityStatus::Unconfirmed,
                    ..
                }
            ));
        });
    }

    #[test]
    fn activity_hook_propagates_kv_io_error() {
        struct FailActivityWrite {
            memory: Arc<Memory>,
            fail: AtomicBool,
        }
        impl KVStoreSync for FailActivityWrite {
            fn read(&self, p: &str, s: &str, k: &str) -> io::Result<Vec<u8>> {
                self.memory.read(p, s, k)
            }
            fn write(&self, p: &str, s: &str, k: &str, buf: Vec<u8>) -> io::Result<()> {
                if s == ACTIVITY_SECONDARY && self.fail.load(Ordering::SeqCst) {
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
        impl PaginatedKVStoreSync for FailActivityWrite {
            fn list_paginated(
                &self,
                p: &str,
                s: &str,
                tok: Option<PageToken>,
            ) -> io::Result<PaginatedListResponse> {
                self.memory.list_paginated(p, s, tok)
            }
        }
        impl tender_ldk_engine::io::BatchKVStoreSync for FailActivityWrite {
            fn write_batch(&self, ops: Vec<tender_ldk_engine::io::BatchOp>) -> io::Result<()> {
                if self.fail.load(Ordering::SeqCst)
                    && ops.iter().any(|op| {
                        matches!(
                            op,
                            tender_ldk_engine::io::BatchOp::Put {
                                secondary_namespace,
                                ..
                            } if secondary_namespace == ACTIVITY_SECONDARY
                        )
                    })
                {
                    return Err(io::Error::new(
                        io::ErrorKind::Other,
                        "activity write failed",
                    ));
                }
                self.memory.write_batch(ops)
            }
        }
        let kv = KvStore::from_store(PaginatedKVStoreSyncWrapper(Arc::new(FailActivityWrite {
            memory: Arc::new(Memory::default()),
            fail: AtomicBool::new(true),
        })));
        let activity = ActivityStore::new(kv);
        let event = Event::PaymentReceived {
            payment_id: PaymentId([70; 32]),
            payment_hash: PaymentHash([71; 32]),
            amount_msat: 5_000,
            custom_records: Vec::new(),
            claim_id: None,
            counterparty_skimmed_fee_msat: None,
        };
        let err = block_on(handle_node_event_with(
            &KvStore::in_memory(),
            &activity,
            &MockSource::default(),
            &event,
            100,
        ))
        .unwrap_err();
        assert!(matches!(
            err,
            ActivityHookError::Store(ActivityStoreError::Kv(KvError::Io { .. }))
        ));
    }

    #[test]
    fn repeat_receives_sharing_a_payment_id_make_a_row_per_claim() {
        let (memory, _, activity) = make_store();
        let claims = [PaymentId([80; 32]), PaymentId([81; 32])];
        block_on(async {
            wait_scan(&activity).await;
            for claim_id in claims {
                let event = Event::PaymentReceived {
                    payment_id: PaymentId([70; 32]),
                    payment_hash: PaymentHash([71; 32]),
                    amount_msat: 5_000,
                    custom_records: Vec::new(),
                    claim_id: Some(claim_id),
                    counterparty_skimmed_fee_msat: None,
                };
                handle_node_event_with(
                    &KvStore::in_memory(),
                    &activity,
                    &MockSource::default(),
                    &event,
                    100,
                )
                .await
                .unwrap();
            }
            let mut rows = memory.list(PRIMARY, ACTIVITY_SECONDARY).unwrap();
            rows.retain(|key| key.starts_with("lr_"));
            rows.sort_unstable();
            assert_eq!(
                rows,
                claims.map(|claim| ActivityId::LnReceive(claim).to_string())
            );
        });
    }

    struct EmptyBaseline;

    impl BaselineNodeSource for EmptyBaseline {
        fn onchain_seed_snapshot(
            &self,
            _splice_txids: Vec<Txid>,
        ) -> impl std::future::Future<Output = Result<OnchainSeedSnapshot, BaselineSeedError>>
        {
            std::future::ready(Ok(OnchainSeedSnapshot {
                best_height: 110,
                corrupt_onchain_records: false,
                deposit_payment_ids: BTreeSet::new(),
                onchain_records: HashMap::new(),
                tx_deltas: BTreeMap::new(),
                tx_statuses: BTreeMap::new(),
                unspent: Vec::new(),
            }))
        }

        fn send_view(
            &self,
            _id: OnchainSendId,
            _query: SendQuery,
        ) -> impl std::future::Future<Output = Result<SendView, BaselineSeedError>> {
            std::future::ready(Ok(SendView::default()))
        }
    }

    /// Reports the first splice-in candidate confirmed and any other unconfirmed.
    struct FirstCandidateConfirmed(Txid);

    impl BaselineNodeSource for FirstCandidateConfirmed {
        fn onchain_seed_snapshot(
            &self,
            splice_txids: Vec<Txid>,
        ) -> impl std::future::Future<Output = Result<OnchainSeedSnapshot, BaselineSeedError>>
        {
            let tx_statuses = splice_txids
                .into_iter()
                .map(|txid| {
                    let status = if txid == self.0 {
                        confirmed_status(FINALIZATION_DEPTH)
                    } else {
                        OnchainTxStatus::Unconfirmed
                    };
                    (txid, Some(status))
                })
                .collect();
            std::future::ready(Ok(OnchainSeedSnapshot {
                best_height: 110,
                corrupt_onchain_records: false,
                deposit_payment_ids: BTreeSet::new(),
                onchain_records: HashMap::new(),
                tx_deltas: BTreeMap::new(),
                tx_statuses,
                unspent: Vec::new(),
            }))
        }

        fn send_view(
            &self,
            _id: OnchainSendId,
            _query: SendQuery,
        ) -> impl std::future::Future<Output = Result<SendView, BaselineSeedError>> {
            std::future::ready(Ok(SendView::default()))
        }
    }

    #[test]
    fn a_baseline_seeds_a_splice_in_from_its_confirmed_candidate_without_finalising_it() {
        let (_, kv, activity) = make_store();
        let id = tender_ldk_engine::UserSpliceId(5);
        let candidate = |byte, added| SpliceInCandidate {
            txid: txid(byte),
            contribution: Some(RecordedContribution {
                added: Sat(added),
                fee: Sat(100),
            }),
        };
        block_on(async {
            wait_scan(&activity).await;
            kv.write_splice_in(&SpliceInRecord {
                user_splice_id: id,
                rate: FeeRate::from_sat_per_kwu(500),
                contribution: None,
                state: SpliceInRecordState::Signed {
                    candidates: vec![candidate(1, 10_000), candidate(2, 9_000)],
                },
            })
            .await
            .unwrap();
            seed_unfinalized_for_baseline_with(
                &FirstCandidateConfirmed(txid(1)),
                &kv,
                &activity,
                200,
            )
            .await
            .unwrap();
            let entry = activity
                .read_entry(ActivityId::SpliceIn(UserSpliceId(id.0)))
                .await
                .unwrap()
                .unwrap();
            assert!(!entry.finalized, "{entry:?}");
            assert!(
                matches!(
                    entry.kind,
                    ActivityKind::SpliceIn {
                        added: Msat(10_000_000),
                        status: SpliceInActivityStatus::Confirmed,
                        txid: Some(seeded),
                        ..
                    } if seeded == txid(1)
                ),
                "{entry:?}"
            );
        });
    }

    struct ConfirmedDirect(Txid);

    impl BaselineNodeSource for ConfirmedDirect {
        fn onchain_seed_snapshot(
            &self,
            splice_txids: Vec<Txid>,
        ) -> impl std::future::Future<Output = Result<OnchainSeedSnapshot, BaselineSeedError>>
        {
            EmptyBaseline.onchain_seed_snapshot(splice_txids)
        }

        fn send_view(
            &self,
            _id: OnchainSendId,
            _query: SendQuery,
        ) -> impl std::future::Future<Output = Result<SendView, BaselineSeedError>> {
            let mut view = SendView::default();
            view.direct
                .tx_statuses
                .insert(self.0, confirmed_status(FINALIZATION_DEPTH));
            std::future::ready(Ok(view))
        }
    }

    #[test]
    fn baseline_seeding_leaves_an_open_send_unfinalized_and_skips_one_closed_under_its_lock() {
        let (_, kv, activity) = make_store();
        let id = OnchainSendId([92; 32]);
        let row = ActivityId::OnchainSend(id);
        let tx = txid(92);
        let send = direct_send(
            "bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080",
            tx,
            10_000,
            500,
        );
        let source = ConfirmedDirect(tx);

        block_on(async {
            wait_scan(&activity).await;
            let held = kv.onchain_sends.lock(id).await;
            kv.write_onchain_send(&held, &send).await.unwrap();
            kv.onchain_sends.set_open(&held, true);

            let (seeded, ()) = tokio::join!(
                biased;
                seed_unfinalized_for_baseline_with(&source, &kv, &activity, 200),
                async {
                    kv.onchain_sends.set_open(&held, false);
                    drop(held);
                }
            );
            seeded.unwrap();
            assert_eq!(activity.read_entry(row).await.unwrap(), None);

            let held = kv.onchain_sends.lock(id).await;
            kv.onchain_sends.set_open(&held, true);
            drop(held);
            seed_unfinalized_for_baseline_with(&source, &kv, &activity, 201)
                .await
                .unwrap();
            let entry = activity.read_entry(row).await.unwrap().unwrap();
            assert!(!entry.finalized);
            assert!(matches!(
                entry.kind,
                ActivityKind::OnchainSend {
                    status: OnchainSendActivityStatus::Confirmed,
                    ..
                }
            ));
        });
    }

    #[test]
    fn baseline_seeding_passes_over_an_undecryptable_value_and_stops_on_other_read_errors() {
        let send_id = OnchainSendId([90; 32]);
        for secondary in [
            ONCHAIN_PAYMENTS_SECONDARY,
            SPLICE_INS_SECONDARY,
            ACTIVITY_SECONDARY,
        ] {
            for kind in [io::ErrorKind::InvalidData, io::ErrorKind::Other] {
                let (memory, healthy, _) = make_store();
                let kv = kv_failing_reads(memory, secondary, kind);
                let activity = ActivityStore::new(kv.clone());
                block_on(async {
                    wait_scan(&activity).await;
                    if secondary == ONCHAIN_PAYMENTS_SECONDARY {
                        let send = direct_send(
                            "bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080",
                            txid(90),
                            10_000,
                            500,
                        );
                        let held = kv.onchain_sends.lock(send_id).await;
                        healthy.write_onchain_send(&held, &send).await.unwrap();
                        kv.onchain_sends.set_open(&held, true);
                    } else {
                        healthy
                            .write_splice_in(&SpliceInRecord {
                                user_splice_id: tender_ldk_engine::UserSpliceId(91),
                                rate: FeeRate::from_sat_per_kwu(500),
                                contribution: None,
                                state: signed(txid(91)),
                            })
                            .await
                            .unwrap();
                    }

                    let seeded =
                        seed_unfinalized_for_baseline_with(&EmptyBaseline, &kv, &activity, 200)
                            .await;

                    if kind == io::ErrorKind::InvalidData {
                        seeded.unwrap();
                        assert!(activity.index_snapshot().await.corrupt_rows_present);
                    } else if secondary == ACTIVITY_SECONDARY {
                        assert!(matches!(
                            seeded,
                            Err(BaselineSeedError::Activity(ActivityStoreError::Kv(
                                KvError::Io { .. }
                            )))
                        ));
                    } else {
                        assert!(matches!(
                            seeded,
                            Err(BaselineSeedError::Kv(KvError::Io { .. }))
                        ));
                    }
                });
            }
        }
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "covers folded restart non-resurrection, historical skip, open seed, and finalized guard"
    )]
    fn folded_os_row_not_resurrected_on_restart_and_finalized_guard() {
        let (_, kv, activity) = make_store();
        let addr = "bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080";
        let folded_id = OnchainSendId([1; 32]);
        let hist_id = OnchainSendId([2; 32]);
        let open_id = OnchainSendId([3; 32]);
        let failed_id = OnchainSendId([4; 32]);
        let tx_folded = txid(31);
        let tx_hist = txid(32);
        let tx_open = txid(33);

        let folded_send = direct_send(addr, tx_folded, 10_000, 500);
        let hist_send = direct_send(addr, tx_hist, 20_000, 500);
        let open_send = direct_send(addr, tx_open, 30_000, 500);
        let failed_send = OnchainSend {
            recorded: Recorded::Failed(crate::onchain_sends::OnchainSendFailure::Refused),
            ..direct_send(addr, tx_open, 15_000, 500)
        };

        let mut confirmed_view = SendView::default();
        confirmed_view
            .direct
            .tx_statuses
            .insert(tx_folded, confirmed_status(FINALIZATION_DEPTH));
        confirmed_view
            .tx_deltas
            .insert(tx_folded, delta(10_500, 0, Some(500), true));
        confirmed_view
            .direct
            .tx_statuses
            .insert(tx_hist, confirmed_status(FINALIZATION_DEPTH));
        confirmed_view
            .tx_deltas
            .insert(tx_hist, delta(20_500, 0, Some(500), true));

        let mut open_view = SendView::default();
        open_view
            .direct
            .tx_statuses
            .insert(tx_open, OnchainTxStatus::Unconfirmed);
        open_view
            .tx_deltas
            .insert(tx_open, delta(30_500, 0, Some(500), true));

        let views = BTreeMap::from([
            (folded_id, confirmed_view.clone()),
            (hist_id, confirmed_view.clone()),
            (open_id, open_view.clone()),
        ]);

        block_on(async {
            wait_scan(&activity).await;
            for (id, send) in [
                (folded_id, &folded_send),
                (hist_id, &hist_send),
                (open_id, &open_send),
            ] {
                let held = kv.onchain_sends.lock(id).await;
                kv.write_onchain_send(&held, send).await.unwrap();
            }

            record_onchain_send(
                &activity,
                folded_id,
                &folded_send,
                &confirmed_view,
                OnchainSendWriteMode::Upsert,
                OnchainSendFinalization::Allow,
                10,
            )
            .await
            .unwrap();

            for i in 0..50_u8 {
                record_ln_receive(
                    &activity,
                    PaymentId([100 + i; 32]),
                    PaymentHash([150 + i; 32]),
                    1_000,
                    Msat(0),
                    true,
                    20 + u64::from(i),
                )
                .await
                .unwrap();
            }

            let step = activity
                .run_checkpoint_step(MaxActivityEntries::new(50).unwrap(), 100)
                .await
                .unwrap();
            assert!(matches!(
                step,
                CheckpointStepOutcome::Pruned {
                    folded_count: 50,
                    ..
                }
            ));
            assert_eq!(
                activity
                    .read_entry(ActivityId::OnchainSend(folded_id))
                    .await
                    .unwrap(),
                None
            );

            let restarted = ActivityStore::new(kv.clone());
            crate::onchain_sends::repair(
                &kv,
                &restarted,
                |id, _| Ok(views.get(&id).cloned().unwrap_or_default()),
                |_, _| Ok(()),
            )
            .await
            .unwrap();
            wait_scan(&restarted).await;

            assert_eq!(
                restarted
                    .read_entry(ActivityId::OnchainSend(folded_id))
                    .await
                    .unwrap(),
                None
            );
            assert_eq!(
                restarted
                    .read_entry(ActivityId::OnchainSend(hist_id))
                    .await
                    .unwrap(),
                None
            );
            assert!(
                restarted
                    .read_entry(ActivityId::OnchainSend(open_id))
                    .await
                    .unwrap()
                    .is_some()
            );

            let meta = restarted.read_meta().await.unwrap();
            let snap = restarted.index_snapshot().await;
            assert_eq!(meta.checkpoint_balance.0 + snap.settled_sum.0, -10_450_000);
            let EntriesSum::Known(total) = snap.total_entries_sum else {
                panic!(
                    "expected known total entries sum, got {:?}",
                    snap.total_entries_sum
                );
            };
            assert_eq!(meta.checkpoint_balance.0 + total.0, -40_950_000);

            record_onchain_send(
                &restarted,
                folded_id,
                &folded_send,
                &confirmed_view,
                OnchainSendWriteMode::Upsert,
                OnchainSendFinalization::Allow,
                200,
            )
            .await
            .unwrap();
            let mut reorged_view = SendView::default();
            reorged_view
                .direct
                .tx_statuses
                .insert(tx_folded, OnchainTxStatus::Unconfirmed);
            record_onchain_send(
                &restarted,
                folded_id,
                &folded_send,
                &reorged_view,
                OnchainSendWriteMode::Upsert,
                OnchainSendFinalization::Allow,
                201,
            )
            .await
            .unwrap();
            let kept_final = restarted
                .read_entry(ActivityId::OnchainSend(folded_id))
                .await
                .unwrap()
                .unwrap();
            assert!(kept_final.finalized);
            assert!(matches!(
                kept_final.kind,
                ActivityKind::OnchainSend {
                    status: OnchainSendActivityStatus::Confirmed,
                    ..
                }
            ));

            record_onchain_send(
                &restarted,
                failed_id,
                &failed_send,
                &SendView::default(),
                OnchainSendWriteMode::Upsert,
                OnchainSendFinalization::Allow,
                202,
            )
            .await
            .unwrap();
            assert!(
                restarted
                    .read_entry(ActivityId::OnchainSend(failed_id))
                    .await
                    .unwrap()
                    .unwrap()
                    .finalized
            );
            let retrying = OnchainSend {
                recorded: Recorded::Negotiating,
                ..failed_send.clone()
            };
            record_onchain_send(
                &restarted,
                failed_id,
                &retrying,
                &SendView::default(),
                OnchainSendWriteMode::Upsert,
                OnchainSendFinalization::Allow,
                203,
            )
            .await
            .unwrap();
            let retried = restarted
                .read_entry(ActivityId::OnchainSend(failed_id))
                .await
                .unwrap()
                .unwrap();
            assert!(!retried.finalized);
            assert!(matches!(
                retried.kind,
                ActivityKind::OnchainSend {
                    status: OnchainSendActivityStatus::Negotiating,
                    ..
                }
            ));
        });
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "exercises concurrent scan and post-scan OnchainWalletSynced replay on attached close txs"
    )]
    fn concurrent_scan_live_cc_entry_preserves_attached_close_txs() {
        let (_, kv, activity) = make_store();
        let ch = ChannelId([77; 32]);
        let close_tx = txid(41);
        let sweep_tx = txid(42);
        let sync_event = Event::OnchainWalletSynced {
            txids: Vec::new(),
            tip_height: 110,
            txs: Vec::new(),
        };

        block_on(async {
            activity
                .update_channel_close(ch, |_, _, _| {
                    Some((
                        ActivityEntry {
                            created_at_secs: 100,
                            finalized: false,
                            kind: ActivityKind::ChannelClose {
                                channel_id: ch,
                                claimed: SignedMsat(50_000_000),
                                closing_type: ClosingType::LocalForce,
                                fee: Some(Msat(1_000_000)),
                                funding_txo: Some(OutPoint::new(txid(40), 0)),
                                status: CloseActivityStatus::Settled,
                                unlock_height: None,
                            },
                        },
                        ChannelCloseTxs {
                            close_txid: Some(close_tx),
                            settled_at_height: None,
                            txs: BTreeMap::from([(
                                sweep_tx,
                                AttachedCloseTx {
                                    claimed: SignedMsat(50_000_000),
                                    fee: Some(Msat(1_000_000)),
                                    is_coop_close: false,
                                },
                            )]),
                        },
                    ))
                })
                .await
                .unwrap();

            let live_before_scan = activity.live_entries().await;
            assert_eq!(live_before_scan, []);
            let empty_snapshot = SnapshotSource(NodeEventSnapshot::OnchainWalletSynced {
                balances: empty_balances(),
                best_height: 110,
                channels: Vec::new(),
                onchain_records: HashMap::new(),
                payment_records: HashMap::new(),
                tx_deltas: BTreeMap::new(),
                tx_statuses: BTreeMap::new(),
                unspent: Vec::new(),
            });

            wait_scan(&activity).await;
            let live_after_scan = activity.live_entries().await;
            assert_eq!(live_after_scan.len(), 1);

            handle_node_event_with_live(
                &kv,
                &activity,
                &empty_snapshot,
                &sync_event,
                &live_before_scan,
                &HashSet::new(),
                Phase1Finalization::Immediate,
                101,
            )
            .await
            .unwrap();
            handle_node_event_with_live(
                &kv,
                &activity,
                &empty_snapshot,
                &sync_event,
                &live_after_scan,
                &HashSet::new(),
                Phase1Finalization::Immediate,
                102,
            )
            .await
            .unwrap();

            let txids = activity.close_txids_for(&[ch]).await.unwrap();
            assert!(txids.contains(&close_tx));
            assert!(txids.contains(&sweep_tx));
            let entry = activity
                .read_entry(ActivityId::ChannelClose(ch))
                .await
                .unwrap()
                .unwrap();
            assert!(!entry.finalized);
            assert_eq!(
                entry.kind,
                ActivityKind::ChannelClose {
                    channel_id: ch,
                    claimed: SignedMsat(50_000_000),
                    closing_type: ClosingType::LocalForce,
                    fee: Some(Msat(1_000_000)),
                    funding_txo: Some(OutPoint::new(txid(40), 0)),
                    status: CloseActivityStatus::Settled,
                    unlock_height: None,
                }
            );
        });
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "covers sub-dust force close and dust-only coop close depth finalization and reconciliation"
    )]
    fn no_payout_sub_dust_force_close_and_dust_coop_close_finalize_after_depth() {
        let (_, _, activity) = make_store();
        let force_ch = ChannelId([81; 32]);
        let dust_coop_ch = ChannelId([82; 32]);
        let empty_sync = Event::OnchainWalletSynced {
            txids: Vec::new(),
            tip_height: 105,
            txs: Vec::new(),
        };
        let mut source = MockSource {
            best_height: 100,
            ..MockSource::default()
        };

        block_on(async {
            wait_scan(&activity).await;
            handle_node_event_with(
                &KvStore::in_memory(),
                &activity,
                &source,
                &Event::ChannelClosed {
                    channel_id: force_ch,
                    user_channel_id: UserChannelId(10),
                    counterparty_node_id: peer(),
                    reason: Some(ClosureReason::HolderForceClosed {
                        broadcasted_latest_txn: Some(true),
                        message: String::from("sub-dust"),
                    }),
                    last_local_balance_msat: Some(300_000),
                    channel_funding_txo: Some(OutPoint::new(txid(50), 0)),
                },
                100,
            )
            .await
            .unwrap();
            handle_node_event_with(
                &KvStore::in_memory(),
                &activity,
                &source,
                &Event::ChannelClosed {
                    channel_id: dust_coop_ch,
                    user_channel_id: UserChannelId(11),
                    counterparty_node_id: peer(),
                    reason: Some(ClosureReason::LocallyInitiatedCooperativeClosure),
                    last_local_balance_msat: Some(400_000),
                    channel_funding_txo: Some(OutPoint::new(txid(51), 0)),
                },
                100,
            )
            .await
            .unwrap();

            let force_early = activity
                .read_entry(ActivityId::ChannelClose(force_ch))
                .await
                .unwrap()
                .unwrap();
            let coop_early = activity
                .read_entry(ActivityId::ChannelClose(dust_coop_ch))
                .await
                .unwrap()
                .unwrap();
            assert!(!force_early.finalized);
            assert_eq!(force_early.net_delta().unwrap(), Priced::Unknown);
            assert!(!coop_early.finalized);

            let mut candidate = None;
            let snap = |sync: u64, bal: u64| SettledReconcileSnapshot {
                balance_uncounted: false,
                has_blocking_pending_part: false,
                has_negotiating_onchain_send: false,
                has_pending_outbound_htlcs: false,
                lightning_synced_secs: Some(sync),
                now_secs: sync,
                onchain_synced_secs: Some(sync),
                settled_balance: Msat(bal),
                wallet_started_at_secs: 50,
            };
            assert_eq!(
                activity
                    .reconcile_settled_snapshot(snap(200, 1_000_000), &mut candidate)
                    .await
                    .unwrap(),
                SettledReconcileResult::Suspended(ReconcileSuspendReason::UnpricedEntries)
            );

            source.best_height = 105;
            handle_node_event_with(&KvStore::in_memory(), &activity, &source, &empty_sync, 105)
                .await
                .unwrap();
            assert!(
                !activity
                    .read_entry(ActivityId::ChannelClose(force_ch))
                    .await
                    .unwrap()
                    .unwrap()
                    .finalized
            );
            assert!(
                !activity
                    .read_entry(ActivityId::ChannelClose(dust_coop_ch))
                    .await
                    .unwrap()
                    .unwrap()
                    .finalized
            );

            source.best_height = 106;
            handle_node_event_with(
                &KvStore::in_memory(),
                &activity,
                &source,
                &Event::OnchainWalletSynced {
                    txids: Vec::new(),
                    tip_height: 106,
                    txs: Vec::new(),
                },
                106,
            )
            .await
            .unwrap();
            let force_final = activity
                .read_entry(ActivityId::ChannelClose(force_ch))
                .await
                .unwrap()
                .unwrap();
            let coop_final = activity
                .read_entry(ActivityId::ChannelClose(dust_coop_ch))
                .await
                .unwrap()
                .unwrap();
            assert!(force_final.finalized);
            assert_eq!(
                force_final.net_delta().unwrap(),
                Priced::Known(SignedMsat::ZERO)
            );
            assert!(coop_final.finalized);
            assert_eq!(
                coop_final.net_delta().unwrap(),
                Priced::Known(SignedMsat(-400_000))
            );

            assert!(matches!(
                activity
                    .reconcile_settled_snapshot(snap(201, 1_000_000), &mut candidate)
                    .await
                    .unwrap(),
                SettledReconcileResult::AwaitingConfirmation(_)
            ));
            assert_eq!(
                activity
                    .reconcile_settled_snapshot(snap(202, 1_000_000), &mut candidate)
                    .await
                    .unwrap(),
                SettledReconcileResult::OpeningBalanceSet(SignedMsat(1_400_000))
            );

            assert!(matches!(
                activity
                    .reconcile_settled_snapshot(snap(203, 700_000), &mut candidate)
                    .await
                    .unwrap(),
                SettledReconcileResult::AwaitingConfirmation(_)
            ));
            assert_eq!(
                activity
                    .reconcile_settled_snapshot(snap(204, 700_000), &mut candidate)
                    .await
                    .unwrap(),
                SettledReconcileResult::EmittedUnattributed {
                    delta: SignedMsat(-300_000),
                    id: UnattributedId(1),
                }
            );
        });
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "covers open send, splice-in, and unconfirmed deposit seeding plus fail-closed error handling"
    )]
    fn baseline_seeding_seeds_unconfirmed_deposit_and_fails_closed_on_error() {
        struct MockBaselineSource {
            fail_onchain: bool,
            onchain_snapshot: Option<OnchainSeedSnapshot>,
            send_views: BTreeMap<OnchainSendId, SendView>,
        }
        impl BaselineNodeSource for MockBaselineSource {
            fn onchain_seed_snapshot(
                &self,
                _splice_txids: Vec<Txid>,
            ) -> impl std::future::Future<Output = Result<OnchainSeedSnapshot, BaselineSeedError>>
            {
                if self.fail_onchain {
                    return std::future::ready(Err(BaselineSeedError::Node(
                        NodeError::CorruptPaymentRecord,
                    )));
                }
                let snap = self.onchain_snapshot.as_ref().unwrap();
                std::future::ready(Ok(OnchainSeedSnapshot {
                    best_height: snap.best_height,
                    corrupt_onchain_records: snap.corrupt_onchain_records,
                    deposit_payment_ids: snap.deposit_payment_ids.clone(),
                    onchain_records: snap.onchain_records.clone(),
                    tx_deltas: snap.tx_deltas.clone(),
                    tx_statuses: snap.tx_statuses.clone(),
                    unspent: snap.unspent.clone(),
                }))
            }

            fn send_view(
                &self,
                id: OnchainSendId,
                _query: SendQuery,
            ) -> impl std::future::Future<Output = Result<SendView, BaselineSeedError>>
            {
                std::future::ready(Ok(self.send_views.get(&id).cloned().unwrap_or_default()))
            }
        }

        let balance_snap =
            |sync_secs: u64, spendable: u64, pending: u64| ReconcileBalanceSnapshot {
                has_negotiating_onchain_send: false,
                has_pending_outbound_htlcs: false,
                report: BalanceReport {
                    balance: Balance {
                        spendable: Msat(spendable),
                        pending: Msat(pending),
                    },
                    close_needs_coins: None,
                    pending: Vec::new(),
                    uncounted: false,
                    synced: WalletSyncTimes {
                        lightning: Some(std::time::Duration::from_secs(sync_secs)),
                        onchain: Some(std::time::Duration::from_secs(sync_secs)),
                    },
                },
            };

        let (_, kv, activity) = make_store();
        let addr = "bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080";
        let open_id = OnchainSendId([61; 32]);
        let open_tx = txid(61);
        let splice_tx = txid(62);
        let deposit_tx = txid(63);
        let deposit_pid = PaymentId(deposit_tx.to_byte_array());
        let splice_uid = tender_ldk_engine::UserSpliceId(123);

        let open_send = direct_send(addr, open_tx, 10_000, 500);
        let mut open_view = SendView::default();
        open_view
            .direct
            .tx_statuses
            .insert(open_tx, OnchainTxStatus::Unconfirmed);
        open_view
            .tx_deltas
            .insert(open_tx, delta(10_500, 0, Some(500), true));

        let deposit_record = onchain_record(
            deposit_pid,
            PaymentKind::Onchain {
                txid: deposit_tx,
                status: ConfirmationStatus::Unconfirmed,
                tx_type: None,
            },
            Some(25_000_000),
            PaymentDirection::Inbound,
            PaymentStatus::Pending,
        );
        let baseline_source = MockBaselineSource {
            fail_onchain: false,
            onchain_snapshot: Some(OnchainSeedSnapshot {
                best_height: 110,
                corrupt_onchain_records: false,
                deposit_payment_ids: BTreeSet::from([deposit_pid.0]),
                onchain_records: HashMap::from([(deposit_pid, Ok(Some(deposit_record.clone())))]),
                tx_deltas: BTreeMap::from([
                    (splice_tx, Some(delta(20_000, 0, Some(1_000), true))),
                    (deposit_tx, Some(delta(0, 25_000, None, true))),
                ]),
                tx_statuses: BTreeMap::from([
                    (splice_tx, Some(OnchainTxStatus::Unconfirmed)),
                    (deposit_tx, Some(OnchainTxStatus::Unconfirmed)),
                ]),
                unspent: vec![UnspentOutput {
                    outpoint: OutPoint::new(deposit_tx, 0),
                    value_sats: 25_000,
                    confirmation_status: ConfirmationStatus::Unconfirmed,
                    is_locked: false,
                    is_internal: false,
                }],
            }),
            send_views: BTreeMap::from([(open_id, open_view)]),
        };

        block_on(async {
            wait_scan(&activity).await;
            let held = kv.onchain_sends.lock(open_id).await;
            kv.write_onchain_send(&held, &open_send).await.unwrap();
            kv.onchain_sends.set_open(&held, true);
            drop(held);
            kv.write_splice_in(&SpliceInRecord {
                user_splice_id: splice_uid,
                rate: FeeRate::from_sat_per_kwu(500),
                contribution: Some(RecordedContribution {
                    added: Sat(19_000),
                    fee: Sat(1_000),
                }),
                state: signed(splice_tx),
            })
            .await
            .unwrap();

            let mut candidate = None;
            let first = reconcile_after_ack_with(
                &baseline_source,
                &kv,
                &activity,
                balance_snap(200, 100_000_000, 25_000_000),
                100,
                &mut candidate,
                200,
            )
            .await
            .unwrap();
            assert!(matches!(
                first,
                SettledReconcileResult::AwaitingConfirmation(_)
            ));
            assert!(
                activity
                    .read_entry(ActivityId::OnchainSend(open_id))
                    .await
                    .unwrap()
                    .is_some()
            );
            assert!(
                activity
                    .read_entry(ActivityId::SpliceIn(UserSpliceId(splice_uid.0)))
                    .await
                    .unwrap()
                    .is_some()
            );
            assert!(
                activity
                    .read_entry(ActivityId::OnchainDeposit(deposit_pid))
                    .await
                    .unwrap()
                    .is_some()
            );

            let second = reconcile_after_ack_with(
                &baseline_source,
                &kv,
                &activity,
                balance_snap(201, 100_000_000, 25_000_000),
                100,
                &mut candidate,
                201,
            )
            .await
            .unwrap();
            let expected_opening = 125_000_000 - (-10_500_000) - (-1_000_000) - 25_000_000;
            assert_eq!(
                second,
                SettledReconcileResult::OpeningBalanceSet(SignedMsat(expected_opening))
            );

            let mut confirmed_source = MockSource {
                best_height: 116,
                ..MockSource::default()
            };
            confirmed_source
                .onchain_records
                .insert(deposit_pid, Ok(Some(deposit_record)));
            confirmed_source
                .tx_deltas
                .insert(deposit_tx, delta(0, 25_000, None, true));
            confirmed_source
                .tx_statuses
                .insert(deposit_tx, confirmed_status(FINALIZATION_DEPTH));
            handle_node_event_with(
                &KvStore::in_memory(),
                &activity,
                &confirmed_source,
                &Event::OnchainWalletSynced {
                    txids: vec![deposit_tx],
                    tip_height: 116,
                    txs: vec![OnchainSyncedTx {
                        txid: deposit_tx,
                        direction: PaymentDirection::Inbound,
                        tx_type: None,
                        payment_id: Some(deposit_pid),
                    }],
                },
                202,
            )
            .await
            .unwrap();
            let balanced = reconcile_after_ack_with(
                &baseline_source,
                &kv,
                &activity,
                balance_snap(203, 125_000_000, 0),
                100,
                &mut candidate,
                203,
            )
            .await
            .unwrap();
            assert_eq!(balanced, SettledReconcileResult::Balanced);
        });

        let (_, fail_kv, fail_activity) = make_store();
        let failing_source = MockBaselineSource {
            fail_onchain: true,
            onchain_snapshot: None,
            send_views: BTreeMap::new(),
        };
        block_on(async {
            wait_scan(&fail_activity).await;
            let mut candidate = Some(PendingCandidate {
                value: SignedMsat(1_000),
                first_seen_lightning_secs: 150,
                first_seen_onchain_secs: 150,
            });
            let res = reconcile_after_ack_with(
                &failing_source,
                &fail_kv,
                &fail_activity,
                balance_snap(200, 50_000, 0),
                100,
                &mut candidate,
                200,
            )
            .await
            .unwrap();
            assert_eq!(res, SettledReconcileResult::SeedFailed);
            assert!(candidate.is_none());
            assert_eq!(
                fail_activity.read_meta().await.unwrap().opening_balance,
                None
            );
        });
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "covers Phase 2 close_txs cleanup, post-fold late sweep skip, and reconciliation absorption"
    )]
    fn folded_cc_deletes_close_txs_and_late_sweep_does_not_rebuild_or_double_count() {
        let (memory, _, activity) = make_store();
        let ch = ChannelId([93; 32]);
        let close_tx = txid(71);
        let late_sweep_tx = txid(72);
        let meta_key = crate::activity_store::close_txs_key_for_test(ch);

        block_on(async {
            wait_scan(&activity).await;
            activity
                .update_channel_close(ch, |_, _, _| {
                    Some((
                        ActivityEntry {
                            created_at_secs: 10,
                            finalized: true,
                            kind: ActivityKind::ChannelClose {
                                channel_id: ch,
                                claimed: SignedMsat(95_000_000),
                                closing_type: ClosingType::Cooperative {
                                    channel_balance: Some(Msat(100_000_000)),
                                },
                                fee: Some(Msat(0)),
                                funding_txo: Some(OutPoint::new(txid(70), 0)),
                                status: CloseActivityStatus::Settled,
                                unlock_height: None,
                            },
                        },
                        ChannelCloseTxs {
                            close_txid: Some(close_tx),
                            settled_at_height: None,
                            txs: BTreeMap::from([(
                                close_tx,
                                AttachedCloseTx {
                                    claimed: SignedMsat(95_000_000),
                                    fee: Some(Msat(0)),
                                    is_coop_close: true,
                                },
                            )]),
                        },
                    ))
                })
                .await
                .unwrap();
            assert!(
                memory
                    .read(PRIMARY, ACTIVITY_META_SECONDARY, &meta_key)
                    .is_ok()
            );

            for i in 0..50_u8 {
                record_ln_receive(
                    &activity,
                    PaymentId([10 + i; 32]),
                    PaymentHash([60 + i; 32]),
                    1_000,
                    Msat(0),
                    true,
                    20 + u64::from(i),
                )
                .await
                .unwrap();
            }
            let step = activity
                .run_checkpoint_step(MaxActivityEntries::new(50).unwrap(), 100)
                .await
                .unwrap();
            assert!(matches!(
                step,
                CheckpointStepOutcome::Pruned {
                    folded_count: 50,
                    ..
                }
            ));
            assert_eq!(
                activity
                    .read_entry(ActivityId::ChannelClose(ch))
                    .await
                    .unwrap(),
                None
            );
            assert!(
                memory
                    .read(PRIMARY, ACTIVITY_META_SECONDARY, &meta_key)
                    .is_err()
            );

            let before_sum = activity.index_snapshot().await.settled_sum;
            let mut candidate = None;
            let snap = |sync: u64, bal: u64| SettledReconcileSnapshot {
                balance_uncounted: false,
                has_blocking_pending_part: false,
                has_negotiating_onchain_send: false,
                has_pending_outbound_htlcs: false,
                lightning_synced_secs: Some(sync),
                now_secs: sync,
                onchain_synced_secs: Some(sync),
                settled_balance: Msat(bal),
                wallet_started_at_secs: 50,
            };
            assert!(matches!(
                activity
                    .reconcile_settled_snapshot(snap(110, 95_050_000), &mut candidate)
                    .await
                    .unwrap(),
                SettledReconcileResult::AwaitingConfirmation(_)
            ));
            assert_eq!(
                activity
                    .reconcile_settled_snapshot(snap(111, 95_050_000), &mut candidate)
                    .await
                    .unwrap(),
                SettledReconcileResult::OpeningBalanceSet(SignedMsat(100_000_000))
            );

            let mut source = MockSource {
                best_height: 120,
                ..MockSource::default()
            };
            source
                .tx_statuses
                .insert(late_sweep_tx, confirmed_status(FINALIZATION_DEPTH));
            source
                .tx_deltas
                .insert(late_sweep_tx, delta(0, 5_000, Some(300), true));
            handle_node_event_with(
                &KvStore::in_memory(),
                &activity,
                &source,
                &Event::OnchainWalletSynced {
                    txids: vec![late_sweep_tx],
                    tip_height: 120,
                    txs: vec![OnchainSyncedTx {
                        txid: late_sweep_tx,
                        direction: PaymentDirection::Inbound,
                        tx_type: Some(TransactionType::Claim {
                            counterparty_node_id: peer(),
                            channel_id: ch,
                        }),
                        payment_id: None,
                    }],
                },
                120,
            )
            .await
            .unwrap();
            assert_eq!(
                activity
                    .read_entry(ActivityId::ChannelClose(ch))
                    .await
                    .unwrap(),
                None
            );
            assert!(
                memory
                    .read(PRIMARY, ACTIVITY_META_SECONDARY, &meta_key)
                    .is_err()
            );
            assert_eq!(activity.index_snapshot().await.settled_sum, before_sum);
            assert!(matches!(
                activity
                    .reconcile_settled_snapshot(snap(121, 100_050_000), &mut candidate)
                    .await
                    .unwrap(),
                SettledReconcileResult::AwaitingConfirmation(_)
            ));
            assert_eq!(
                activity
                    .reconcile_settled_snapshot(snap(122, 100_050_000), &mut candidate)
                    .await
                    .unwrap(),
                SettledReconcileResult::EmittedUnattributed {
                    delta: SignedMsat(5_000_000),
                    id: UnattributedId(1),
                }
            );
        });
    }

    #[test]
    fn corrupt_close_txs_metadata_passed_over_untouched_and_suspends_reconcile() {
        let (memory, _, activity) = make_store();
        let ch = ChannelId([95; 32]);
        let meta_key = crate::activity_store::close_txs_key_for_test(ch);
        let raw_bad = vec![0xff, 0x00, 0xab];
        memory
            .write(PRIMARY, ACTIVITY_META_SECONDARY, &meta_key, raw_bad.clone())
            .unwrap();

        block_on(async {
            wait_scan(&activity).await;
            handle_node_event_with(
                &KvStore::in_memory(),
                &activity,
                &MockSource {
                    best_height: 100,
                    ..MockSource::default()
                },
                &Event::ChannelClosed {
                    channel_id: ch,
                    user_channel_id: UserChannelId(20),
                    counterparty_node_id: peer(),
                    reason: Some(ClosureReason::HolderForceClosed {
                        broadcasted_latest_txn: Some(true),
                        message: String::from("corrupt meta"),
                    }),
                    last_local_balance_msat: Some(50_000_000),
                    channel_funding_txo: Some(OutPoint::new(txid(80), 0)),
                },
                100,
            )
            .await
            .unwrap();
            assert_eq!(activity.close_txids_for(&[ch]).await.unwrap(), Vec::new());
            assert_eq!(
                memory
                    .read(PRIMARY, ACTIVITY_META_SECONDARY, &meta_key)
                    .unwrap(),
                raw_bad
            );
            assert!(activity.index_snapshot().await.corrupt_rows_present);

            let mut candidate = None;
            let res = activity
                .reconcile_settled_snapshot(
                    SettledReconcileSnapshot {
                        balance_uncounted: false,
                        has_blocking_pending_part: false,
                        has_negotiating_onchain_send: false,
                        has_pending_outbound_htlcs: false,
                        lightning_synced_secs: Some(200),
                        now_secs: 200,
                        onchain_synced_secs: Some(200),
                        settled_balance: Msat(100_000),
                        wallet_started_at_secs: 100,
                    },
                    &mut candidate,
                )
                .await
                .unwrap();
            assert_eq!(
                res,
                SettledReconcileResult::Suspended(ReconcileSuspendReason::CorruptRows)
            );
            assert!(candidate.is_none());
        });
    }

    fn close_event(
        channel_id: ChannelId,
        reason: Option<ClosureReason>,
        last_local_balance_msat: Option<u64>,
        channel_funding_txo: Option<OutPoint>,
    ) -> Event {
        Event::ChannelClosed {
            channel_id,
            user_channel_id: UserChannelId(1),
            counterparty_node_id: peer(),
            reason,
            last_local_balance_msat,
            channel_funding_txo,
        }
    }

    fn balances_with_revoked(channel_id: ChannelId) -> BalanceDetails {
        BalanceDetails {
            total_onchain_balance_sats: 0,
            spendable_onchain_balance_sats: 0,
            total_anchor_channels_reserve_sats: 0,
            total_lightning_balance_sats: 0,
            lightning_balances: vec![LightningBalance::CounterpartyRevokedOutputClaimable {
                channel_id,
                counterparty_node_id: peer(),
                amount_satoshis: 10_000,
            }],
            pending_balances_from_channel_closures: Vec::new(),
        }
    }

    #[test]
    fn channel_closed_processing_error_depends_on_funding() {
        let (_, kv, activity) = make_store();
        let source = MockSource {
            best_height: 100,
            ..MockSource::default()
        };
        let funded = ChannelId([0x11; 32]);
        let unfunded = ChannelId([0x12; 32]);
        let unfunded_zero = ChannelId([0x13; 32]);
        let err = |msg: &str| {
            Some(ClosureReason::ProcessingError {
                err: String::from(msg),
            })
        };

        block_on(async {
            wait_scan(&activity).await;
            let got = handle_node_event_with(
                &kv,
                &activity,
                &source,
                &close_event(
                    funded,
                    err("closing_signed stalled"),
                    Some(50_000_000),
                    Some(OutPoint::new(txid(11), 0)),
                ),
                100,
            )
            .await
            .unwrap();
            assert_eq!(got, Some(ClosingType::LocalForce));
            assert!(matches!(
                activity
                    .read_entry(ActivityId::ChannelClose(funded))
                    .await
                    .unwrap()
                    .unwrap()
                    .kind,
                ActivityKind::ChannelClose {
                    closing_type: ClosingType::LocalForce,
                    ..
                }
            ));

            let got = handle_node_event_with(
                &kv,
                &activity,
                &source,
                &close_event(unfunded, err("open failed"), Some(10_000), None),
                101,
            )
            .await
            .unwrap();
            assert_eq!(got, Some(ClosingType::Other));
            assert!(matches!(
                activity
                    .read_entry(ActivityId::ChannelClose(unfunded))
                    .await
                    .unwrap()
                    .unwrap()
                    .kind,
                ActivityKind::ChannelClose {
                    closing_type: ClosingType::Other,
                    ..
                }
            ));

            let got = handle_node_event_with(
                &kv,
                &activity,
                &source,
                &close_event(unfunded_zero, err("never funded"), None, None),
                102,
            )
            .await
            .unwrap();
            assert_eq!(got, Some(ClosingType::Other));
            assert_eq!(
                activity
                    .read_entry(ActivityId::ChannelClose(unfunded_zero))
                    .await
                    .unwrap(),
                None
            );
        });
    }

    #[test]
    fn channel_closed_revoked_and_corrupt_match_returned_closing_type() {
        let (memory, kv, activity) = make_store();
        let revoked_ch = ChannelId([0x14; 32]);
        let corrupt_ch = ChannelId([0x18; 32]);
        let source = MockSource {
            best_height: 100,
            balances: Some(balances_with_revoked(revoked_ch)),
            ..MockSource::default()
        };

        block_on(async {
            wait_scan(&activity).await;
            let got = handle_node_event_with(
                &kv,
                &activity,
                &source,
                &close_event(
                    revoked_ch,
                    Some(ClosureReason::LocallyInitiatedCooperativeClosure),
                    Some(50_000_000),
                    Some(OutPoint::new(txid(14), 0)),
                ),
                103,
            )
            .await
            .unwrap();
            assert_eq!(got, Some(ClosingType::Revoked));
            assert!(matches!(
                activity
                    .read_entry(ActivityId::ChannelClose(revoked_ch))
                    .await
                    .unwrap()
                    .unwrap()
                    .kind,
                ActivityKind::ChannelClose {
                    closing_type: ClosingType::Revoked,
                    ..
                }
            ));

            let bad_key = ActivityId::ChannelClose(corrupt_ch).to_string();
            memory
                .write(
                    PRIMARY,
                    crate::kv::ACTIVITY_SECONDARY,
                    &bad_key,
                    vec![0xff, 0x01],
                )
                .unwrap();
            let corrupt_got = handle_node_event_with(
                &kv,
                &activity,
                &source,
                &close_event(
                    corrupt_ch,
                    Some(ClosureReason::ProcessingError {
                        err: String::from("stall"),
                    }),
                    Some(25_000_000),
                    Some(OutPoint::new(txid(18), 0)),
                ),
                109,
            )
            .await
            .unwrap();
            assert_eq!(corrupt_got, Some(ClosingType::LocalForce));
            assert_eq!(
                memory
                    .read(PRIMARY, crate::kv::ACTIVITY_SECONDARY, &bad_key)
                    .unwrap(),
                vec![0xff, 0x01]
            );
        });
    }

    #[test]
    fn corrupt_close_txs_preserves_existing_readable_row_closing_type() {
        let (memory, kv, activity) = make_store();
        let coop_ch = ChannelId([0x19; 32]);
        let other_ch = ChannelId([0x1a; 32]);
        let raw_bad = vec![0xff, 0x00, 0xab];
        let source = MockSource {
            best_height: 100,
            ..MockSource::default()
        };
        let revoked_source = MockSource {
            best_height: 100,
            balances: Some(balances_with_revoked(other_ch)),
            ..MockSource::default()
        };
        let coop_expected = ClosingType::Cooperative {
            channel_balance: Some(Msat(40_000_000)),
        };
        let cases = [
            (
                coop_ch,
                close_event(
                    coop_ch,
                    Some(ClosureReason::LocallyInitiatedCooperativeClosure),
                    Some(40_000_000),
                    Some(OutPoint::new(txid(19), 0)),
                ),
                &source,
                close_event(coop_ch, None, None, None),
                coop_expected,
            ),
            (
                other_ch,
                close_event(other_ch, None, Some(10_000), None),
                &revoked_source,
                close_event(
                    other_ch,
                    Some(ClosureReason::ProcessingError {
                        err: String::from("stall"),
                    }),
                    Some(50_000_000),
                    Some(OutPoint::new(txid(20), 0)),
                ),
                ClosingType::Other,
            ),
        ];

        block_on(async {
            wait_scan(&activity).await;
            for (ch, initial, next_source, incoming, expected) in cases {
                let meta_key = crate::activity_store::close_txs_key_for_test(ch);
                let got = handle_node_event_with(&kv, &activity, &source, &initial, 110)
                    .await
                    .unwrap();
                assert_eq!(got, Some(expected));
                memory
                    .write(PRIMARY, ACTIVITY_META_SECONDARY, &meta_key, raw_bad.clone())
                    .unwrap();
                let got = handle_node_event_with(&kv, &activity, next_source, &incoming, 111)
                    .await
                    .unwrap();
                assert_eq!(got, Some(expected));
                assert_eq!(
                    memory
                        .read(PRIMARY, ACTIVITY_META_SECONDARY, &meta_key)
                        .unwrap(),
                    raw_bad
                );
            }
        });
    }

    #[test]
    fn channel_closed_existing_rows_retain_type_on_other() {
        let (_, kv, activity) = make_store();
        let existing_coop = ChannelId([0x16; 32]);
        let existing_force = ChannelId([0x17; 32]);
        let source = MockSource {
            best_height: 100,
            ..MockSource::default()
        };

        block_on(async {
            wait_scan(&activity).await;
            let expected_coop = Some(ClosingType::Cooperative {
                channel_balance: Some(Msat(40_000_000)),
            });
            assert_eq!(
                handle_node_event_with(
                    &kv,
                    &activity,
                    &source,
                    &close_event(
                        existing_coop,
                        Some(ClosureReason::LocallyInitiatedCooperativeClosure),
                        Some(40_000_000),
                        Some(OutPoint::new(txid(16), 0)),
                    ),
                    105,
                )
                .await
                .unwrap(),
                expected_coop
            );
            assert_eq!(
                handle_node_event_with(
                    &kv,
                    &activity,
                    &source,
                    &close_event(existing_coop, None, None, None),
                    106,
                )
                .await
                .unwrap(),
                expected_coop
            );
            assert_eq!(
                handle_node_event_with(
                    &kv,
                    &activity,
                    &source,
                    &close_event(
                        existing_force,
                        Some(ClosureReason::HolderForceClosed {
                            broadcasted_latest_txn: Some(true),
                            message: String::from("user"),
                        }),
                        Some(30_000_000),
                        Some(OutPoint::new(txid(17), 0)),
                    ),
                    107,
                )
                .await
                .unwrap(),
                Some(ClosingType::LocalForce)
            );
            assert_eq!(
                handle_node_event_with(
                    &kv,
                    &activity,
                    &source,
                    &close_event(
                        existing_force,
                        Some(ClosureReason::DisconnectedPeer),
                        None,
                        None,
                    ),
                    108,
                )
                .await
                .unwrap(),
                Some(ClosingType::LocalForce)
            );
        });
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "verifies deferral, checkpoint survival, and post-commit finalization in one sequence"
    )]
    fn finalize_committed_onchain_deposits_defers_while_unfinished_sync_is_pending() {
        let (_, _, activity) = make_store();
        let pid = PaymentId([0x61; 32]);
        let deposit_txid = txid(0x61);
        let max = MaxActivityEntries::new(tender_core::activity::PRUNE_BATCH).unwrap();

        block_on(async {
            wait_scan(&activity).await;
            for i in 0..u8::try_from(tender_core::activity::PRUNE_BATCH - 1).unwrap() {
                let mut id = [0_u8; 32];
                id[0] = i + 1;
                let _ = activity
                    .upsert_entry(ActivityEntry {
                        created_at_secs: u64::from(i) + 1,
                        finalized: true,
                        kind: ActivityKind::LnReceive {
                            amount: Msat(1_000),
                            fee: Msat(0),
                            payment_hash: PaymentHash(id),
                            payment_id: PaymentId(id),
                        },
                    })
                    .await
                    .unwrap();
            }
            let _ = activity
                .upsert_entry(ActivityEntry {
                    created_at_secs: 60,
                    finalized: false,
                    kind: ActivityKind::LnSend {
                        amount: Msat(2_000),
                        failure: None,
                        fee: None,
                        payment_hash: Some(PaymentHash([0xfd; 32])),
                        payment_id: PaymentId([0xfd; 32]),
                        status: LnSendActivityStatus::Pending,
                    },
                })
                .await
                .unwrap();
            let _ = activity
                .upsert_entry(ActivityEntry {
                    created_at_secs: 100,
                    finalized: false,
                    kind: ActivityKind::OnchainDeposit {
                        amount: Msat(25_000_000),
                        confirmations: FINALIZATION_DEPTH,
                        in_balance: true,
                        payment_id: pid,
                        status: OnchainActivityStatus::Confirmed,
                        txid: deposit_txid,
                    },
                })
                .await
                .unwrap();

            // While an unfinished sync is pending, committed statuses return None and post-scan
            // finalization defers cleanly without finalizing the deposit.
            let balances = empty_balances();
            let outcome = finalize_committed_onchain_activity_with(
                &activity,
                &[],
                &balances,
                |_| true,
                |_| None,
            )
            .await
            .unwrap();
            assert_eq!(outcome, StartupOnchainFinalization::Deferred);
            let still_unfinalized = activity
                .read_entry(ActivityId::OnchainDeposit(pid))
                .await
                .unwrap()
                .expect("deposit stays live");
            assert!(!still_unfinalized.finalized);

            // An intervening checkpoint must not fold or prune the unfinalized deposit.
            activity.run_checkpoint_step(max, 200).await.unwrap();
            let survived = activity
                .read_entry(ActivityId::OnchainDeposit(pid))
                .await
                .unwrap()
                .expect("unfinalized deposit survived checkpoint");
            assert!(!survived.finalized);

            // Once persisted statuses report the deposit at finalization depth, startup
            // finalization completes and flips finalized to true.
            let outcome = finalize_committed_onchain_activity_with(
                &activity,
                &[],
                &balances,
                |_| true,
                |txids| {
                    assert_eq!(txids, &[deposit_txid]);
                    Some((
                        110,
                        vec![(
                            deposit_txid,
                            Some(OnchainTxStatus::Confirmed {
                                block_hash: BlockHash::from_byte_array([0x61; 32]),
                                confirmations: FINALIZATION_DEPTH,
                                height: 105,
                            }),
                        )],
                    ))
                },
            )
            .await
            .unwrap();
            assert_eq!(outcome, StartupOnchainFinalization::Completed);
            let finalized = activity
                .read_entry(ActivityId::OnchainDeposit(pid))
                .await
                .unwrap()
                .expect("deposit present");
            assert!(finalized.finalized);
        });
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "sets up both pruned and live-finalized deposits to exercise stale live refresh"
    )]
    fn stale_live_refresh_cannot_resurrect_pruned_or_downgrade_finalized_onchain_deposit() {
        let (_, kv, activity) = make_store();
        let pruned_pid = PaymentId([0x62; 32]);
        let pruned_txid = txid(0x62);
        let finalized_pid = PaymentId([0x63; 32]);
        let finalized_txid = txid(0x63);
        let max = MaxActivityEntries::new(tender_core::activity::PRUNE_BATCH).unwrap();

        let pruned_entry = ActivityEntry {
            created_at_secs: 10,
            finalized: false,
            kind: ActivityKind::OnchainDeposit {
                amount: Msat(15_000_000),
                confirmations: FINALIZATION_DEPTH,
                in_balance: true,
                payment_id: pruned_pid,
                status: OnchainActivityStatus::Confirmed,
                txid: pruned_txid,
            },
        };
        let finalized_entry = ActivityEntry {
            created_at_secs: 200,
            finalized: false,
            kind: ActivityKind::OnchainDeposit {
                amount: Msat(12_000_000),
                confirmations: FINALIZATION_DEPTH,
                in_balance: true,
                payment_id: finalized_pid,
                status: OnchainActivityStatus::Confirmed,
                txid: finalized_txid,
            },
        };

        let mut source = MockSource {
            best_height: 111,
            tx_statuses: BTreeMap::from([
                (
                    pruned_txid,
                    OnchainTxStatus::Confirmed {
                        block_hash: BlockHash::from_byte_array([0x62; 32]),
                        confirmations: FINALIZATION_DEPTH + 1,
                        height: 105,
                    },
                ),
                (
                    finalized_txid,
                    OnchainTxStatus::Confirmed {
                        block_hash: BlockHash::from_byte_array([0x63; 32]),
                        confirmations: FINALIZATION_DEPTH + 1,
                        height: 105,
                    },
                ),
            ]),
            unspent: vec![
                UnspentOutput {
                    confirmation_status: ConfirmationStatus::Confirmed {
                        block_hash: BlockHash::from_byte_array([0x62; 32]),
                        height: 105,
                        timestamp: 100,
                    },
                    is_internal: false,
                    is_locked: false,
                    outpoint: OutPoint::new(pruned_txid, 0),
                    value_sats: 15_000,
                },
                UnspentOutput {
                    confirmation_status: ConfirmationStatus::Confirmed {
                        block_hash: BlockHash::from_byte_array([0x63; 32]),
                        height: 105,
                        timestamp: 100,
                    },
                    is_internal: false,
                    is_locked: false,
                    outpoint: OutPoint::new(finalized_txid, 0),
                    value_sats: 12_000,
                },
            ],
            ..MockSource::default()
        };
        source.onchain_records.insert(
            pruned_pid,
            Ok(Some(onchain_record(
                pruned_pid,
                PaymentKind::Onchain {
                    txid: pruned_txid,
                    status: ConfirmationStatus::Confirmed {
                        block_hash: BlockHash::from_byte_array([0x62; 32]),
                        height: 105,
                        timestamp: 100,
                    },
                    tx_type: None,
                },
                Some(15_000_000),
                PaymentDirection::Inbound,
                PaymentStatus::Succeeded,
            ))),
        );
        source.onchain_records.insert(
            finalized_pid,
            Ok(Some(onchain_record(
                finalized_pid,
                PaymentKind::Onchain {
                    txid: finalized_txid,
                    status: ConfirmationStatus::Confirmed {
                        block_hash: BlockHash::from_byte_array([0x63; 32]),
                        height: 105,
                        timestamp: 100,
                    },
                    tx_type: None,
                },
                Some(12_000_000),
                PaymentDirection::Inbound,
                PaymentStatus::Succeeded,
            ))),
        );

        block_on(async {
            wait_scan(&activity).await;
            let _ = activity.upsert_entry(pruned_entry.clone()).await.unwrap();
            for i in 0..u8::try_from(tender_core::activity::PRUNE_BATCH).unwrap() {
                let mut id = [0_u8; 32];
                id[0] = i + 1;
                let _ = activity
                    .upsert_entry(ActivityEntry {
                        created_at_secs: 50 + u64::from(i),
                        finalized: true,
                        kind: ActivityKind::LnReceive {
                            amount: Msat(1_000),
                            fee: Msat(0),
                            payment_hash: PaymentHash(id),
                            payment_id: PaymentId(id),
                        },
                    })
                    .await
                    .unwrap();
            }
            let _ = activity
                .upsert_entry(finalized_entry.clone())
                .await
                .unwrap();

            // Snapshot live_entries as Phase 1 does before Phase 2 finalizes and prunes.
            let stale_live = activity.live_entries().await;

            // Phase 2 finalizes both deposits and checkpoints: pruned_pid (oldest) is folded and
            // pruned, while finalized_pid remains live with finalized=true.
            finalize_onchain_deposit(&activity, pruned_pid)
                .await
                .unwrap();
            finalize_onchain_deposit(&activity, finalized_pid)
                .await
                .unwrap();
            activity.run_checkpoint_step(max, 500).await.unwrap();

            assert_eq!(
                activity
                    .read_entry(ActivityId::OnchainDeposit(pruned_pid))
                    .await
                    .unwrap(),
                None
            );
            let live_finalized = activity
                .read_entry(ActivityId::OnchainDeposit(finalized_pid))
                .await
                .unwrap()
                .expect("newer deposit remains live");
            assert!(live_finalized.finalized);

            let meta_before = activity.read_meta().await.unwrap();
            let snap_before = activity.index_snapshot().await;
            assert!(snap_before.index_ready);
            let total_before = meta_before.checkpoint_balance.0 + snap_before.settled_sum.0;

            // Replay Phase 1 refresh using the stale snapshot at tip 111 (confirmations 7 != 6).
            let deferred = apply_onchain_wallet_synced(
                &kv,
                &activity,
                &source,
                &[],
                &stale_live,
                &HashSet::new(),
                Phase1Finalization::DeferToPhase2,
                600,
            )
            .await
            .unwrap();

            assert_eq!(deferred, Vec::new());
            assert_eq!(
                activity
                    .read_entry(ActivityId::OnchainDeposit(pruned_pid))
                    .await
                    .unwrap(),
                None,
                "pruned deposit must not be resurrected by stale live refresh"
            );
            let still_finalized = activity
                .read_entry(ActivityId::OnchainDeposit(finalized_pid))
                .await
                .unwrap()
                .expect("live finalized deposit remains present");
            assert!(
                still_finalized.finalized,
                "finalized deposit must not be downgraded to unfinalized by stale live refresh"
            );

            let meta_after = activity.read_meta().await.unwrap();
            let snap_after = activity.index_snapshot().await;
            assert_eq!(
                meta_after.checkpoint_balance.0 + snap_after.settled_sum.0,
                total_before
            );
        });
    }

    #[test]
    fn wallet_sync_stale_splice_in_snapshot_does_not_overwrite_confirmed_candidate() {
        let (_, kv, activity) = make_store();
        let uid = UserSpliceId(77);
        let cand_a = txid(0x71);
        let cand_b = txid(0x72);
        let stale_a = ActivityEntry {
            created_at_secs: 100,
            finalized: false,
            kind: ActivityKind::SpliceIn {
                added: Msat(10_000_000),
                confirmations: 0,
                fee: Msat(300_000),
                status: SpliceInActivityStatus::Unconfirmed,
                txid: Some(cand_a),
                user_splice_id: uid,
            },
        };
        let confirmed_b = ActivityEntry {
            created_at_secs: 100,
            finalized: false,
            kind: ActivityKind::SpliceIn {
                added: Msat(10_000_000),
                confirmations: 2,
                fee: Msat(400_000),
                status: SpliceInActivityStatus::Confirmed,
                txid: Some(cand_b),
                user_splice_id: uid,
            },
        };
        let source = MockSource {
            best_height: 120,
            tx_statuses: BTreeMap::from([
                (
                    cand_a,
                    OnchainTxStatus::Conflicted {
                        by: txid(0x99),
                        height: 110,
                    },
                ),
                (
                    cand_b,
                    OnchainTxStatus::Confirmed {
                        block_hash: BlockHash::from_byte_array([0x19; 32]),
                        confirmations: 2,
                        height: 119,
                    },
                ),
            ]),
            ..MockSource::default()
        };

        block_on(async {
            wait_scan(&activity).await;
            // Snapshot live_entries while si_<uid> points to candidate A, then simulate
            // ChannelReady locking candidate B (removing the active splice-in record and
            // updating si_<uid> to confirmed candidate B) before wallet sync writes back.
            let _ = activity.upsert_entry(stale_a.clone()).await.unwrap();
            let live_snapshot = vec![stale_a];
            let _ = activity.upsert_entry(confirmed_b.clone()).await.unwrap();

            apply_onchain_wallet_synced(
                &kv,
                &activity,
                &source,
                &[],
                &live_snapshot,
                &HashSet::new(),
                Phase1Finalization::Immediate,
                200,
            )
            .await
            .unwrap();

            assert_eq!(
                activity
                    .read_entry(ActivityId::SpliceIn(uid))
                    .await
                    .unwrap(),
                Some(confirmed_b)
            );
        });
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "sets up both pruned and live-finalized anchor bumps to exercise stale live refresh"
    )]
    fn stale_live_refresh_cannot_resurrect_pruned_or_downgrade_finalized_anchor_bump() {
        let (_, kv, activity) = make_store();
        let pruned_txid = txid(0x81);
        let finalized_txid = txid(0x82);
        let ch = ChannelId([0x83; 32]);
        let max = MaxActivityEntries::new(tender_core::activity::PRUNE_BATCH).unwrap();

        let pruned_entry = ActivityEntry {
            created_at_secs: 10,
            finalized: false,
            kind: ActivityKind::AnchorBump {
                channel_id: Some(ch),
                confirmations: FINALIZATION_DEPTH,
                fee: Some(Msat(1_500_000)),
                is_canonical: true,
                status: OnchainActivityStatus::Confirmed,
                txid: pruned_txid,
            },
        };
        let finalized_entry = ActivityEntry {
            created_at_secs: 200,
            finalized: false,
            kind: ActivityKind::AnchorBump {
                channel_id: Some(ch),
                confirmations: FINALIZATION_DEPTH,
                fee: Some(Msat(1_200_000)),
                is_canonical: true,
                status: OnchainActivityStatus::Confirmed,
                txid: finalized_txid,
            },
        };
        let source = MockSource {
            best_height: 111,
            tx_deltas: BTreeMap::from([
                (
                    pruned_txid,
                    WalletTxDelta {
                        fee_sats: Some(1_500),
                        is_canonical: true,
                        received_sats: 0,
                        sent_sats: 1_500,
                    },
                ),
                (
                    finalized_txid,
                    WalletTxDelta {
                        fee_sats: Some(1_200),
                        is_canonical: true,
                        received_sats: 0,
                        sent_sats: 1_200,
                    },
                ),
            ]),
            tx_statuses: BTreeMap::from([
                (
                    pruned_txid,
                    OnchainTxStatus::Confirmed {
                        block_hash: BlockHash::from_byte_array([0x81; 32]),
                        confirmations: FINALIZATION_DEPTH + 1,
                        height: 105,
                    },
                ),
                (
                    finalized_txid,
                    OnchainTxStatus::Confirmed {
                        block_hash: BlockHash::from_byte_array([0x82; 32]),
                        confirmations: FINALIZATION_DEPTH + 1,
                        height: 105,
                    },
                ),
            ]),
            ..MockSource::default()
        };

        block_on(async {
            wait_scan(&activity).await;
            let _ = activity.upsert_entry(pruned_entry.clone()).await.unwrap();
            for i in 0..u8::try_from(tender_core::activity::PRUNE_BATCH).unwrap() {
                let mut id = [0_u8; 32];
                id[0] = i + 1;
                let _ = activity
                    .upsert_entry(ActivityEntry {
                        created_at_secs: 50 + u64::from(i),
                        finalized: true,
                        kind: ActivityKind::LnReceive {
                            amount: Msat(1_000),
                            fee: Msat(0),
                            payment_hash: PaymentHash(id),
                            payment_id: PaymentId(id),
                        },
                    })
                    .await
                    .unwrap();
            }
            let _ = activity
                .upsert_entry(finalized_entry.clone())
                .await
                .unwrap();

            let stale_live = activity.live_entries().await;

            finalize_anchor_bump(&activity, pruned_txid).await.unwrap();
            finalize_anchor_bump(&activity, finalized_txid)
                .await
                .unwrap();
            activity.run_checkpoint_step(max, 500).await.unwrap();

            assert_eq!(
                activity
                    .read_entry(ActivityId::AnchorBump(pruned_txid))
                    .await
                    .unwrap(),
                None
            );
            let live_finalized = activity
                .read_entry(ActivityId::AnchorBump(finalized_txid))
                .await
                .unwrap()
                .expect("newer anchor bump stays live");
            assert!(live_finalized.finalized);

            let meta_before = activity.read_meta().await.unwrap();
            let snap_before = activity.index_snapshot().await;
            let total_before = meta_before.checkpoint_balance.0 + snap_before.settled_sum.0;

            let deferred = apply_onchain_wallet_synced(
                &kv,
                &activity,
                &source,
                &[],
                &stale_live,
                &HashSet::new(),
                Phase1Finalization::DeferToPhase2,
                600,
            )
            .await
            .unwrap();
            assert_eq!(deferred, Vec::new());
            assert_eq!(
                activity
                    .read_entry(ActivityId::AnchorBump(pruned_txid))
                    .await
                    .unwrap(),
                None,
                "pruned anchor bump must not be resurrected by stale live refresh"
            );
            let still_finalized = activity
                .read_entry(ActivityId::AnchorBump(finalized_txid))
                .await
                .unwrap()
                .expect("live finalized anchor bump remains present");
            assert!(
                still_finalized.finalized,
                "finalized anchor bump must not be downgraded by stale live refresh"
            );

            let meta_after = activity.read_meta().await.unwrap();
            let snap_after = activity.index_snapshot().await;
            assert_eq!(
                meta_after.checkpoint_balance.0 + snap_after.settled_sum.0,
                total_before
            );
        });
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "exercises Phase 1 deferral, over-limit checkpoint, replay, startup deferral, and finalization for AnchorBump and ChannelClose"
    )]
    fn phase1_defers_anchor_bump_and_channel_close_finalization_across_checkpoint_and_replay() {
        let (_, kv, activity) = make_store();
        let anchor_txid = txid(0x84);
        let close_txid = txid(0x85);
        let close_ch = ChannelId([0x86; 32]);
        let max = MaxActivityEntries::new(tender_core::activity::PRUNE_BATCH).unwrap();

        let source = MockSource {
            best_height: 110,
            tx_deltas: BTreeMap::from([
                (
                    anchor_txid,
                    WalletTxDelta {
                        fee_sats: Some(2_000),
                        is_canonical: true,
                        received_sats: 0,
                        sent_sats: 2_000,
                    },
                ),
                (
                    close_txid,
                    WalletTxDelta {
                        fee_sats: Some(500),
                        is_canonical: true,
                        received_sats: 40_000,
                        sent_sats: 0,
                    },
                ),
            ]),
            tx_statuses: BTreeMap::from([
                (
                    anchor_txid,
                    OnchainTxStatus::Confirmed {
                        block_hash: BlockHash::from_byte_array([0x84; 32]),
                        confirmations: FINALIZATION_DEPTH,
                        height: 105,
                    },
                ),
                (
                    close_txid,
                    OnchainTxStatus::Confirmed {
                        block_hash: BlockHash::from_byte_array([0x85; 32]),
                        confirmations: FINALIZATION_DEPTH,
                        height: 105,
                    },
                ),
            ]),
            ..MockSource::default()
        };

        let sync_ev = Event::OnchainWalletSynced {
            tip_height: 110,
            txids: vec![anchor_txid, close_txid],
            txs: vec![
                OnchainSyncedTx {
                    direction: PaymentDirection::Outbound,
                    payment_id: None,
                    tx_type: Some(TransactionType::AnchorBump {
                        channel_id: close_ch,
                        counterparty_node_id: peer(),
                    }),
                    txid: anchor_txid,
                },
                OnchainSyncedTx {
                    direction: PaymentDirection::Inbound,
                    payment_id: None,
                    tx_type: Some(TransactionType::CooperativeClose {
                        channel_id: close_ch,
                        counterparty_node_id: peer(),
                    }),
                    txid: close_txid,
                },
            ],
        };
        let close_ev = Event::ChannelClosed {
            channel_id: close_ch,
            user_channel_id: UserChannelId(1),
            counterparty_node_id: peer(),
            reason: Some(ClosureReason::LocallyInitiatedCooperativeClosure),
            last_local_balance_msat: Some(45_000_000),
            channel_funding_txo: Some(OutPoint::new(txid(0x87), 0)),
        };

        block_on(async {
            wait_scan(&activity).await;
            let old_count = tender_core::activity::PRUNE_BATCH;
            for i in 0..u8::try_from(old_count).unwrap() {
                let mut id = [0_u8; 32];
                id[0] = i + 1;
                let _ = activity
                    .upsert_entry(ActivityEntry {
                        created_at_secs: u64::from(i) + 1,
                        finalized: true,
                        kind: ActivityKind::LnReceive {
                            amount: Msat(1_000),
                            fee: Msat(0),
                            payment_hash: PaymentHash(id),
                            payment_id: PaymentId(id),
                        },
                    })
                    .await
                    .unwrap();
            }

            // Phase 1 writes both AnchorBump and ChannelClose with finalized=false and defers both.
            let sync_outcome =
                handle_node_event_phase1_with(&kv, &activity, &source, &sync_ev, 100)
                    .await
                    .unwrap();
            assert!(
                sync_outcome
                    .finalize_onchain_entries
                    .contains(&ActivityId::AnchorBump(anchor_txid))
            );
            assert!(
                sync_outcome
                    .finalize_onchain_entries
                    .contains(&ActivityId::ChannelClose(close_ch))
            );

            let close_outcome =
                handle_node_event_phase1_with(&kv, &activity, &source, &close_ev, 101)
                    .await
                    .unwrap();
            assert_eq!(
                close_outcome.finalize_onchain_entries,
                vec![ActivityId::ChannelClose(close_ch)]
            );

            let ab = activity
                .read_entry(ActivityId::AnchorBump(anchor_txid))
                .await
                .unwrap()
                .expect("ab_ written");
            let cc = activity
                .read_entry(ActivityId::ChannelClose(close_ch))
                .await
                .unwrap()
                .expect("cc_ written");
            assert!(!ab.finalized);
            assert!(!cc.finalized);

            // Over-limit checkpoint folds old finalized rows without pruning unfinalized ab_ / cc_.
            activity.run_checkpoint_step(max, 200).await.unwrap();
            assert!(
                activity
                    .read_entry(ActivityId::AnchorBump(anchor_txid))
                    .await
                    .unwrap()
                    .is_some()
            );
            assert!(
                activity
                    .read_entry(ActivityId::ChannelClose(close_ch))
                    .await
                    .unwrap()
                    .is_some()
            );

            let old_total = i128::try_from(old_count).unwrap() * 1_000;
            let expected_total = old_total - 2_000_000 + (40_000_000 - 45_000_000);
            let meta = activity.read_meta().await.unwrap();
            let snap = activity.index_snapshot().await;
            assert_eq!(meta.checkpoint_balance.0 + snap.settled_sum.0, old_total);

            // Simulated crash replay before producer commit keeps total identical (zero double count).
            let _ = handle_node_event_phase1_with(&kv, &activity, &source, &sync_ev, 210)
                .await
                .unwrap();
            let _ = handle_node_event_phase1_with(&kv, &activity, &source, &close_ev, 211)
                .await
                .unwrap();
            let meta_replay = activity.read_meta().await.unwrap();
            let snap_replay = activity.index_snapshot().await;
            assert_eq!(
                meta_replay.checkpoint_balance.0 + snap_replay.settled_sum.0,
                old_total
            );

            // Post-scan startup finalization defers while BDK committed_tx_statuses is None.
            let balances = empty_balances();
            assert_eq!(
                finalize_committed_onchain_activity_with(
                    &activity,
                    &[],
                    &balances,
                    |_| true,
                    |_| None
                )
                .await
                .unwrap(),
                StartupOnchainFinalization::Deferred
            );
            assert!(
                !activity
                    .read_entry(ActivityId::AnchorBump(anchor_txid))
                    .await
                    .unwrap()
                    .unwrap()
                    .finalized
            );
            assert!(
                !activity
                    .read_entry(ActivityId::ChannelClose(close_ch))
                    .await
                    .unwrap()
                    .unwrap()
                    .finalized
            );

            // Once BDK commits but ChannelManager has not yet persisted ChannelClosed, ab_
            // finalizes while cc_ stays unfinalized and returns Deferred.
            let committed_fn = |txids: &[Txid]| {
                Some((
                    110,
                    txids
                        .iter()
                        .map(|&id| (id, source.tx_statuses.get(&id).cloned()))
                        .collect(),
                ))
            };
            assert_eq!(
                finalize_committed_onchain_activity_with(
                    &activity,
                    &[],
                    &balances,
                    |_| false,
                    committed_fn,
                )
                .await
                .unwrap(),
                StartupOnchainFinalization::Deferred
            );
            assert!(
                activity
                    .read_entry(ActivityId::AnchorBump(anchor_txid))
                    .await
                    .unwrap()
                    .unwrap()
                    .finalized
            );
            assert!(
                !activity
                    .read_entry(ActivityId::ChannelClose(close_ch))
                    .await
                    .unwrap()
                    .unwrap()
                    .finalized
            );

            // Once ChannelManager also commits ChannelClosed, cc_ finalizes cleanly and total stays exact.
            assert_eq!(
                finalize_committed_onchain_activity_with(
                    &activity,
                    &[],
                    &balances,
                    |id| id == close_ch,
                    committed_fn,
                )
                .await
                .unwrap(),
                StartupOnchainFinalization::Completed
            );
            assert!(
                activity
                    .read_entry(ActivityId::ChannelClose(close_ch))
                    .await
                    .unwrap()
                    .unwrap()
                    .finalized
            );
            let meta_after = activity.read_meta().await.unwrap();
            let snap_after = activity.index_snapshot().await;
            assert_eq!(
                meta_after.checkpoint_balance.0 + snap_after.settled_sum.0,
                expected_total
            );
        });
    }
}
