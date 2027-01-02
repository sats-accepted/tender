//! Spec 00, One balance; spec 01, The API; spec 03, The balance: reads the node's channels,
//! balances, on-chain outputs, fee estimate, and `tender / splice_ins` records into the core's
//! `compute_balance`.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use tender_core::amount::{Msat, Sat};
use tender_core::balance::{
    Balance, BalanceSnapshot, CloseFundingNeeded, LiveSpliceIn, PendingPart, UnconfirmedCoin,
    compute_balance, synced_at,
};
use tender_core::closing::{ChannelClaim, Claim, ClosingHold, Listing, MaxSweepFeeShare};
use tender_core::error::ErrorKind;
use tender_core::fee_rate::{Bid, FeeRate, MaxSweepFeeRate, SatPerVb};
use tender_core::outgoing::{Htlc, HtlcState, SendInFlight, SendStatus, StuckSendAfter};
use tender_ldk_engine::bitcoin::{OutPoint, Txid};
use tender_ldk_engine::lightning::chain::channelmonitor::BalanceSource;
use tender_ldk_engine::lightning::ln::channel_state::SpliceCandidateStatus;
use tender_ldk_engine::lightning::ln::channelmanager::PaymentId;
use tender_ldk_engine::lightning::ln::types::ChannelId;
use tender_ldk_engine::lightning_types::payment::PaymentHash;
use tender_ldk_engine::payment::{
    ConfirmationStatus, OnchainTxStatus, PaymentStatus, UnspentOutput,
};
use tender_ldk_engine::{
    BalanceDetails, ChannelDetails, InboundHTLCDetails, InboundHTLCStateDetails, LightningBalance,
    Node, OutboundHTLCDetails, OutboundHTLCStateDetails, PendingSweepBalance, SpliceCandidate,
    SpliceParameters, SweepHoldReason, UserSpliceId,
};
use tokio::task::JoinError;

use crate::Wallet;
use crate::channels::closing;
use crate::hand_off::HandOffs;
use crate::kv::{KvError, SpliceInRecord, SpliceInRecordState, SpliceInRecords};
use crate::locks::held_coins;
use crate::onchain_sends::has_unrounded_send;
use crate::splice_in::{self, SpliceInConfig, candidate_signed, reported_round};
use crate::splice_out::funding_fee_rate;

#[derive(Debug, thiserror::Error)]
pub enum BalanceError {
    #[error(transparent)]
    Kv(#[from] KvError),
    #[error("reading the balance: the runtime shut down")]
    Shutdown(#[source] JoinError),
}

impl BalanceError {
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::Kv(_) => ErrorKind::Internal,
            Self::Shutdown(_) => ErrorKind::Transient,
        }
    }
}

/// The balance, its pending parts, and whether funds exist that it leaves out.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BalanceReport {
    pub balance: Balance,
    pub close_needs_coins: Option<CloseFundingNeeded>,
    pub pending: Vec<PendingPart<Txid, ChannelId, PaymentHash>>,
    /// Whether funds may exist that neither spendable nor pending includes (spec 03, The balance).
    pub uncounted: bool,
    /// Read from the same node status as the balance.
    pub synced: WalletSyncTimes,
}

/// When each of the node's wallets last synced, since the Unix epoch; `None` until it has.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct WalletSyncTimes {
    pub lightning: Option<Duration>,
    pub onchain: Option<Duration>,
}

impl WalletSyncTimes {
    /// When the chain view behind a balance last synced, by the core's `synced_at`.
    #[must_use]
    pub fn synced_at(self) -> Option<Duration> {
        synced_at(self.lightning, self.onchain)
    }
}

fn monitored(
    balance: &LightningBalance,
    listing: impl Fn(ChannelId) -> Listing,
) -> ChannelClaim<ChannelId> {
    let (channel, amount, claim) = match *balance {
        LightningBalance::ClaimableAwaitingConfirmations {
            channel_id,
            amount_satoshis,
            confirmation_height,
            source: BalanceSource::HolderForceClosed,
            ..
        } => (
            channel_id,
            amount_satoshis,
            Claim::HolderForceClosed {
                height: confirmation_height,
            },
        ),
        LightningBalance::ClaimableAwaitingConfirmations {
            channel_id,
            amount_satoshis,
            source:
                BalanceSource::CoopClose | BalanceSource::CounterpartyForceClosed | BalanceSource::Htlc,
            ..
        }
        | LightningBalance::ClaimableOnChannelClose {
            channel_id,
            amount_satoshis,
            ..
        }
        | LightningBalance::ContentiousClaimable {
            channel_id,
            amount_satoshis,
            ..
        }
        | LightningBalance::CounterpartyRevokedOutputClaimable {
            channel_id,
            amount_satoshis,
            ..
        }
        | LightningBalance::MaybePreimageClaimableHTLC {
            channel_id,
            amount_satoshis,
            ..
        }
        | LightningBalance::MaybeTimeoutClaimableHTLC {
            channel_id,
            amount_satoshis,
            ..
        } => (channel_id, amount_satoshis, Claim::Monitored),
    };
    ChannelClaim {
        channel: Some(channel),
        listing: listing(channel),
        claim,
        amount: Sat(amount),
    }
}

/// The transaction LDK's sweeper last knew to spend an output, once it has built or seen one.
fn spending_txid(balance: &PendingSweepBalance) -> Option<Txid> {
    match *balance {
        PendingSweepBalance::AwaitingThresholdConfirmations {
            latest_spending_txid,
            ..
        }
        | PendingSweepBalance::BroadcastAwaitingConfirmation {
            latest_spending_txid,
            ..
        } => Some(latest_spending_txid),
        PendingSweepBalance::PendingBroadcast { .. } => None,
    }
}

fn closing_hold(reason: SweepHoldReason) -> ClosingHold {
    match reason {
        SweepHoldReason::FeeRateOverLimit {
            estimate_sat_per_1000_weight,
            max_sat_per_1000_weight,
        } => {
            let estimate = FeeRate::from_sat_per_kwu(u64::from(estimate_sat_per_1000_weight))
                .sat_per_vb_ceil();
            // Floor with max(1) so 253 sat/kWu -> 1 sat/vB and estimate > limit holds strictly.
            let limit_vb = (u64::from(max_sat_per_1000_weight) / 250).max(1);
            #[expect(
                clippy::expect_used,
                reason = "limit_vb is clamped with .max(1) and SatPerVb::MIN is 1"
            )]
            let limit = MaxSweepFeeRate(
                SatPerVb::new(limit_vb).expect("limit_vb is clamped to at least 1 sat/vB"),
            );
            ClosingHold::FeeOverLimit { estimate, limit }
        }
        SweepHoldReason::FeeShareOverLimit {
            fee_sat,
            max_percent,
        } => {
            #[expect(
                clippy::expect_used,
                reason = "SweepFeePercent and MaxSweepFeeShare both validate 1..=99"
            )]
            let max_share = MaxSweepFeeShare::new(max_percent.as_u8())
                .expect("SweepFeePercent is validated in 1..=99");
            ClosingHold::FeeOverShare {
                fee: Msat::from(Sat(fee_sat)),
                max_share,
            }
        }
        SweepHoldReason::Uneconomic { fee_sat } => ClosingHold::Uneconomic {
            fee: Msat::from(Sat(fee_sat)),
        },
    }
}

fn swept(
    balance: &PendingSweepBalance,
    settled: &BTreeSet<Txid>,
    listing: impl Fn(ChannelId) -> Listing,
) -> ChannelClaim<ChannelId> {
    let (channel, amount, claim) = match *balance {
        PendingSweepBalance::AwaitingThresholdConfirmations {
            channel_id,
            latest_spending_txid,
            amount_satoshis,
            ..
        }
        | PendingSweepBalance::BroadcastAwaitingConfirmation {
            channel_id,
            latest_spending_txid,
            amount_satoshis,
            ..
        } => {
            let claim = if settled.contains(&latest_spending_txid) {
                Claim::Settled
            } else {
                Claim::Swept
            };
            (channel_id, amount_satoshis, claim)
        }
        PendingSweepBalance::PendingBroadcast {
            channel_id,
            amount_satoshis,
            hold,
        } => (
            channel_id,
            amount_satoshis,
            Claim::Unswept {
                hold: hold.map(closing_hold),
            },
        ),
    };
    ChannelClaim {
        channel,
        listing: channel.map_or(Listing::Unlisted, listing),
        claim,
        amount: Sat(amount),
    }
}

fn pending_inbound_htlc_msat(htlc: &InboundHTLCDetails) -> Option<Msat> {
    match htlc.state {
        Some(
            InboundHTLCStateDetails::AwaitingCommitmentToRemoveFulfill
            | InboundHTLCStateDetails::AwaitingRemoteRevokeToAdd
            | InboundHTLCStateDetails::Committed,
        ) => Some(Msat(htlc.amount_msat)),
        Some(
            InboundHTLCStateDetails::AwaitingRemoteRevokeToRemoveFail
            | InboundHTLCStateDetails::AwaitingRemoteRevokeToRemoveFulfill,
        )
        | None => None,
    }
}

const fn htlc_state(state: Option<&OutboundHTLCStateDetails>) -> HtlcState {
    match state {
        None => HtlcState::Unreadable,
        Some(
            OutboundHTLCStateDetails::AwaitingCommitmentToRemoveSuccess
            | OutboundHTLCStateDetails::AwaitingForward
            | OutboundHTLCStateDetails::AwaitingRemoteRevokeToRemoveFailure
            | OutboundHTLCStateDetails::AwaitingRemoteRevokeToRemoveSuccess,
        ) => HtlcState::Settled,
        Some(
            OutboundHTLCStateDetails::AwaitingRemoteRevokeToAdd
            | OutboundHTLCStateDetails::Committed,
        ) => HtlcState::InFlight,
    }
}

/// The sends whose HTLCs open `channels` list, in the order of their hashes.
fn sends(
    channels: &[ChannelDetails],
    status: impl Fn(PaymentHash) -> SendStatus,
    ages: impl FnOnce() -> BTreeMap<PaymentHash, Duration>,
) -> Vec<SendInFlight<PaymentHash>> {
    let by_hash = channels
        .iter()
        .filter(|channel| !closing(channel))
        .flat_map(|channel| &channel.pending_outbound_htlcs)
        .fold(
            BTreeMap::<PaymentHash, Vec<Htlc>>::new(),
            |mut by_hash, htlc: &OutboundHTLCDetails| {
                by_hash.entry(htlc.payment_hash).or_default().push(Htlc {
                    amount: Msat(htlc.amount_msat),
                    timeout_height: htlc.cltv_expiry,
                    state: htlc_state(htlc.state.as_ref()),
                });
                by_hash
            },
        );
    let read: Vec<_> = by_hash
        .into_iter()
        .map(|(payment_hash, htlcs)| (payment_hash, status(payment_hash), htlcs))
        .collect();
    // After the records: a retry starts its clock, then has its record read pending again.
    let ages = ages();
    read.into_iter()
        .map(|(payment_hash, status, htlcs)| SendInFlight {
            payment_hash,
            status,
            age: ages.get(&payment_hash).copied(),
            htlcs,
        })
        .collect()
}

fn send_status(node: &Node, payment_hash: PaymentHash) -> SendStatus {
    // LDK Node's ID of a BOLT 11 send is its hash (`send_internal`, src/payment/bolt11.rs).
    match node.payment_record(&PaymentId(payment_hash.0)) {
        Err(error) => {
            log::warn!("reading the record of the send {payment_hash} in flight: {error}");
            SendStatus::Unclear
        }
        Ok(None) => SendStatus::Unclear,
        Ok(Some(record)) => match record.details.status {
            PaymentStatus::Failed => SendStatus::Unclear,
            PaymentStatus::Pending => SendStatus::Pending,
            PaymentStatus::Succeeded => SendStatus::Succeeded,
        },
    }
}

struct SpliceInGroup<'a> {
    id: Option<UserSpliceId>,
    entries: Vec<(&'a SpliceCandidate, u64)>,
}

fn collect_live_splice_ins(
    channels: &[ChannelDetails],
    records: &[SpliceInRecord],
    config: SpliceInConfig,
) -> (Vec<LiveSpliceIn<Txid>>, bool) {
    let mut live = Vec::new();
    let mut missing_record = false;
    for channel in channels
        .iter()
        .filter(|channel| !closing(channel) && channel.counterparty.node_id == config.lsp)
    {
        let Some(details) = channel.splice_details.as_ref() else {
            continue;
        };
        let confirmed = details
            .confirmed_candidate
            .as_ref()
            .map(|candidate| (candidate.txid, candidate.confirmations));
        // RBF rounds double-spend the same input and carry our contribution forward
        // (rust-lightning 5db304c channel_state.rs:753-759, :799-801); collapse each group.
        let groups: Vec<SpliceInGroup<'_>> = details
            .candidates
            .iter()
            .filter_map(|candidate| {
                let contribution = candidate.contribution.as_ref()?;
                let SpliceParameters::In { amount_sats } = contribution.parameters else {
                    return None;
                };
                Some((contribution.user_splice_id, candidate, amount_sats))
            })
            .fold(
                Vec::new(),
                |mut groups: Vec<SpliceInGroup<'_>>, (id, candidate, amount_sats)| {
                    if let Some(group) = groups.iter_mut().find(|group| group.id == id) {
                        group.entries.push((candidate, amount_sats));
                    } else {
                        groups.push(SpliceInGroup {
                            id,
                            entries: vec![(candidate, amount_sats)],
                        });
                    }
                    groups
                },
            );
        for group in groups {
            let chosen = reported_round(&group.entries, confirmed, |(candidate, _)| candidate);
            let Some((candidate, amount_sats)) = chosen else {
                continue;
            };
            let signed = candidate_signed(candidate, confirmed);
            let matched = group
                .id
                .and_then(|id| records.iter().find(|record| record.user_splice_id == id))
                .or_else(|| {
                    group.entries.iter().find_map(|(entry, _)| {
                        let SpliceCandidateStatus::Negotiated { txid, .. } = entry.status else {
                            return None;
                        };
                        records.iter().find(|record| {
                            matches!(
                                &record.state,
                                SpliceInRecordState::Signed { candidates }
                                    if candidates.iter().any(|c| c.txid == txid)
                            )
                        })
                    })
                });
            match matched {
                None => missing_record = true,
                Some(_) => live.push(LiveSpliceIn {
                    added: Sat(amount_sats),
                    signed,
                }),
            }
        }
    }
    (live, missing_record)
}

/// The node's calls that one balance reads its channels and coins from.
trait Reads {
    fn channels(&self) -> Vec<ChannelDetails>;
    /// Whether a closed channel has claims that still need the wallet's coins.
    fn bump_claims_open(&self) -> bool;
    /// Confirmed coins a waiting close or HTLC claim needs before it can broadcast.
    fn close_bump_status(&self) -> Option<CloseFundingNeeded>;
    /// The sweeps that the on-chain wallet has confirmed.
    fn settled(&self) -> BTreeSet<Txid>;
    fn unspent(&self) -> Vec<UnspentOutput>;
    /// The outpoints locked for a reason that was lost.
    fn held(&self) -> Vec<OutPoint>;
    fn balances(&self) -> BalanceDetails;
    fn tip(&self) -> u32;
}

impl Reads for Node {
    fn channels(&self) -> Vec<ChannelDetails> {
        self.list_channels()
    }

    fn bump_claims_open(&self) -> bool {
        self.has_open_bump_claims()
    }

    fn close_bump_status(&self) -> Option<CloseFundingNeeded> {
        if self.fail_stop().is_some() {
            return None;
        }
        Node::close_bump_status(self).map(|need| CloseFundingNeeded {
            min: Sat(need.min_sat),
            recommended: Sat(need.recommended_sat),
            unconfirmed: Sat(need.unconfirmed_coins_sat),
        })
    }

    fn settled(&self) -> BTreeSet<Txid> {
        let onchain = self.onchain_payment();
        self.list_balances()
            .pending_balances_from_channel_closures
            .iter()
            .filter_map(spending_txid)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter(|txid| {
                matches!(
                    onchain.tx_status(txid),
                    Some(OnchainTxStatus::Confirmed { .. })
                )
            })
            .collect()
    }

    fn unspent(&self) -> Vec<UnspentOutput> {
        self.onchain_payment().list_unspent()
    }

    fn held(&self) -> Vec<OutPoint> {
        self.input_owners_report().held
    }

    fn balances(&self) -> BalanceDetails {
        self.list_balances()
    }

    fn tip(&self) -> u32 {
        self.status().current_best_block.height
    }
}

struct Sample {
    /// Those listed alike at the start and the end of the reads.
    channels: Vec<ChannelDetails>,
    changed: BTreeSet<ChannelId>,
    close_needs_coins: Option<CloseFundingNeeded>,
    has_open_bump_claims: bool,
    settled: BTreeSet<Txid>,
    unspent: Vec<UnspentOutput>,
    held: Vec<OutPoint>,
    balances: BalanceDetails,
    tip: u32,
}

impl Sample {
    fn listing(&self, id: ChannelId) -> Listing {
        if self.changed.contains(&id) {
            return Listing::Changed;
        }
        match self
            .channels
            .iter()
            .find(|channel| channel.channel_id == id)
        {
            None => Listing::Unlisted,
            Some(channel) if closing(channel) => Listing::Closing,
            Some(_) => Listing::Open,
        }
    }

    fn claims(&self) -> Vec<ChannelClaim<ChannelId>> {
        let listing = |id| self.listing(id);
        let monitors = self.balances.lightning_balances.iter();
        let sweeper = self.balances.pending_balances_from_channel_closures.iter();
        monitors
            .map(|balance| monitored(balance, listing))
            .chain(sweeper.map(|balance| swept(balance, &self.settled, listing)))
            .collect()
    }
}

/// The channels listed in only one of two reads, or closing or funded otherwise in the other.
fn changed(before: &[ChannelDetails], after: &[ChannelDetails]) -> BTreeSet<ChannelId> {
    let by_id = |channels: &[ChannelDetails]| -> BTreeMap<ChannelId, (bool, Option<OutPoint>)> {
        channels
            .iter()
            .map(|channel| (channel.channel_id, (closing(channel), channel.funding_txo)))
            .collect()
    };
    let (before, after) = (by_id(before), by_id(after));
    before
        .keys()
        .chain(after.keys())
        .filter(|id| before.get(*id) != after.get(*id))
        .copied()
        .collect()
}

fn sample(node: &impl Reads) -> Sample {
    // Spec 03, The balance: coins read after the balances could be in both, and so could an
    // output released between the tip and the balances, were the tip read first.
    let mut channels = node.channels();
    // After the channels: LDK's monitor creates a force-close's claims before it is delisted.
    let has_open_bump_claims = node.bump_claims_open();
    let close_needs_coins = node.close_bump_status();
    // Before the coins: a sweep that confirms after they are read is not among them.
    let settled = node.settled();
    // After the channels: a starting splice-in locks its coins, then adds its candidate.
    let unspent = node.unspent();
    let held = node.held();
    let balances = node.balances();
    let tip = node.tip();
    let changed = changed(&channels, &node.channels());
    channels.retain(|channel| !changed.contains(&channel.channel_id));
    Sample {
        channels,
        changed,
        close_needs_coins,
        has_open_bump_claims,
        settled,
        unspent,
        held,
        balances,
        tip,
    }
}

/// The first sample no channel changed across, or the last of three.
fn settled_sample(node: &impl Reads) -> Sample {
    let first = sample(node);
    (1..3).fold(first, |last, _| {
        if last.changed.is_empty() {
            last
        } else {
            sample(node)
        }
    })
}

/// What the wallet's locked coins add to a balance.
struct LockedCoins {
    /// The splice-in being negotiated that holds them.
    negotiating: Option<LiveSpliceIn<Txid>>,
    /// Whether some are in neither number.
    unaccounted: bool,
}

fn locked_coins(
    unspent: &[UnspentOutput],
    held: &[OutPoint],
    has_live_splice_in_candidate: bool,
    records: &[SpliceInRecord],
) -> LockedCoins {
    let has_held = !held_coins(held, unspent).is_empty();
    if has_live_splice_in_candidate {
        return LockedCoins {
            negotiating: None,
            unaccounted: has_held,
        };
    }
    // Coins locked before `funding_contributed` creates a candidate, or awaiting `DiscardFunding`
    // release (ldk-node c99d02a src/event.rs:3196), are never dropped silently.
    let locked = || {
        unspent
            .iter()
            .filter(|output| output.is_locked && !held.contains(&output.outpoint))
    };
    let confirmed: Vec<Sat> = locked()
        .filter(|output| {
            matches!(
                output.confirmation_status,
                ConfirmationStatus::Confirmed { .. }
            )
        })
        .map(|output| Sat(output.value_sats))
        .collect();
    let has_negotiating = records
        .iter()
        .any(|record| matches!(record.state, SpliceInRecordState::Negotiating));
    let negotiating = (has_negotiating && !confirmed.is_empty()).then(|| LiveSpliceIn {
        added: Sat(confirmed
            .iter()
            .fold(0_u64, |acc, sat| acc.saturating_add(sat.0))),
        signed: None,
    });
    let unrecorded = !has_negotiating && !confirmed.is_empty();
    let has_unconfirmed = locked()
        .any(|output| matches!(output.confirmation_status, ConfirmationStatus::Unconfirmed));
    LockedCoins {
        negotiating,
        unaccounted: has_held || unrecorded || has_unconfirmed,
    }
}

fn report(
    sample: &Sample,
    sends: Vec<SendInFlight<PaymentHash>>,
    stuck_send_after: StuckSendAfter,
    funding_fee_rate: FeeRate,
    splice_records: &SpliceInRecords,
    has_negotiating_send: bool,
    config: SpliceInConfig,
) -> BalanceReport {
    let Sample {
        channels,
        changed,
        close_needs_coins,
        has_open_bump_claims,
        settled: _,
        unspent,
        held,
        balances: _,
        tip,
    } = sample;
    let spendable = channels
        .iter()
        .filter(|channel| !closing(channel))
        .map(|channel| Msat(channel.outbound_capacity_msat))
        .collect();
    // Read open-channel HTLCs from the same ChannelDetails snapshot as spendable so deferred
    // ChainMonitor persistence cannot double-count a claimed HTLC (spec 03, The balance).
    let incoming_htlcs = channels
        .iter()
        .filter(|channel| !closing(channel))
        .flat_map(|channel| channel.pending_inbound_htlcs.iter())
        .filter_map(pending_inbound_htlc_msat)
        .collect();
    let unconfirmed = unspent
        .iter()
        .filter(|output| {
            !output.is_locked
                && matches!(output.confirmation_status, ConfirmationStatus::Unconfirmed)
        })
        .map(|output| UnconfirmedCoin {
            txid: output.outpoint.txid,
            value: Sat(output.value_sats),
        })
        .collect();
    let confirmed = splice_in::confirmed_unreserved_coins(unspent)
        .into_iter()
        .map(|coin| coin.value)
        .collect();
    let (mut live_splice_ins, missing_record) =
        collect_live_splice_ins(channels, &splice_records.records, config);
    let has_live_splice_in_candidate = !live_splice_ins.is_empty() || missing_record;
    let locked = locked_coins(
        unspent,
        held,
        has_live_splice_in_candidate,
        &splice_records.records,
    );
    live_splice_ins.extend(locked.negotiating);
    let (channel, _) = splice_in::channel_state(
        config.lsp,
        channels,
        &splice_records.records,
        has_negotiating_send,
        *has_open_bump_claims,
    );
    let bid = Bid::resolve(None, funding_fee_rate, config.max_splice_in_fee_rate);

    let computed = compute_balance(BalanceSnapshot {
        spendable,
        incoming_htlcs,
        unconfirmed,
        confirmed,
        live_splice_ins,
        channel,
        bid,
        max_splice_in_fee_share: config.max_splice_in_fee_share,
        claims: sample.claims(),
        tip: *tip,
        sends,
        stuck_send_after,
        has_closing_or_changed_channel: !changed.is_empty() || channels.iter().any(closing),
        has_missing_splice_in_record: missing_record,
        has_unaccounted_locked_coins: locked.unaccounted,
        has_undecodable_splice_in_record: splice_records.undecodable > 0,
    });
    BalanceReport {
        balance: computed.balance,
        close_needs_coins: *close_needs_coins,
        pending: computed.pending,
        uncounted: computed.uncounted,
        synced: WalletSyncTimes::default(),
    }
}

struct NodeBalanceSnapshot {
    sample: Sample,
    sends: Vec<SendInFlight<PaymentHash>>,
    funding_fee_rate: FeeRate,
    has_negotiating_send: bool,
    has_pending_outbound_htlcs: bool,
    synced: WalletSyncTimes,
}

pub(crate) struct ReconcileBalanceSnapshot {
    pub(crate) has_negotiating_onchain_send: bool,
    pub(crate) has_pending_outbound_htlcs: bool,
    pub(crate) report: BalanceReport,
}

pub(crate) async fn reconcile_balance_snapshot(
    node: &std::sync::Arc<Node>,
    kv: &crate::kv::KvStore,
    hand_offs: &HandOffs,
    config: SpliceInConfig,
) -> Result<ReconcileBalanceSnapshot, BalanceError> {
    let has_negotiating_onchain_send = kv.has_negotiating_onchain_send().await?;
    let negotiating_sends = kv.negotiating_onchain_sends(None).await?;
    let stuck_after = hand_offs.stuck_after();
    let hand_offs = hand_offs.clone();
    let node = std::sync::Arc::clone(node);
    let snapshot = tokio::runtime::Handle::current()
        .spawn_blocking(move || read_node_balance_snapshot(&node, &negotiating_sends, &hand_offs))
        .await
        .map_err(BalanceError::Shutdown)?;
    let splice_records = kv.list_splice_ins().await?;
    let report = BalanceReport {
        synced: snapshot.synced,
        ..report(
            &snapshot.sample,
            snapshot.sends,
            stuck_after,
            snapshot.funding_fee_rate,
            &splice_records,
            snapshot.has_negotiating_send,
            config,
        )
    };
    Ok(ReconcileBalanceSnapshot {
        has_negotiating_onchain_send,
        has_pending_outbound_htlcs: snapshot.has_pending_outbound_htlcs,
        report,
    })
}

fn read_node_balance_snapshot(
    node: &Node,
    negotiating_sends: &[UserSpliceId],
    hand_offs: &HandOffs,
) -> NodeBalanceSnapshot {
    // Check round existence before reading channels so a round created between the two
    // shows in one of them.
    let has_negotiating_send = has_unrounded_send(negotiating_sends, |splice| {
        !node.splice_out_rounds(vec![splice]).is_empty()
    });
    let sample = settled_sample(node);
    let has_pending_outbound_htlcs = sample
        .channels
        .iter()
        .any(|channel| !channel.pending_outbound_htlcs.is_empty());
    let sends = sends(
        &sample.channels,
        |payment_hash| send_status(node, payment_hash),
        || hand_offs.ages(),
    );
    let funding_fee_rate = funding_fee_rate(node);
    let status = node.status();
    NodeBalanceSnapshot {
        sample,
        sends,
        funding_fee_rate,
        has_negotiating_send,
        has_pending_outbound_htlcs,
        synced: WalletSyncTimes {
            lightning: status
                .latest_lightning_wallet_sync_timestamp
                .map(Duration::from_secs),
            onchain: status
                .latest_onchain_wallet_sync_timestamp
                .map(Duration::from_secs),
        },
    }
}

impl Wallet {
    /// The balance as the node's chain view has it, which LDK Node's background sync keeps
    /// current, and when that view last synced.
    ///
    /// # Errors
    ///
    /// Reading `tender / splice_ins` or `tender / onchain_payments` fails, or the runtime shuts
    /// down.
    pub async fn balance(&self) -> Result<BalanceReport, BalanceError> {
        let negotiating_sends = self.kv.negotiating_onchain_sends(None).await?;
        // Node before splice_ins KV: a newly started splice-in's record is written before LDK
        // creates its candidate.
        let hand_offs = self.hand_offs.clone();
        let snapshot = self
            .blocking(move |node| read_node_balance_snapshot(node, &negotiating_sends, &hand_offs))
            .await
            .map_err(BalanceError::Shutdown)?;
        let splice_records = self.kv.list_splice_ins().await?;
        let config = SpliceInConfig {
            lsp: self.lsp,
            max_splice_in_fee_rate: self.max_splice_in_fee_rate,
            max_splice_in_fee_share: self.max_splice_in_fee_share,
        };
        Ok(BalanceReport {
            synced: snapshot.synced,
            ..report(
                &snapshot.sample,
                snapshot.sends,
                self.hand_offs.stuck_after(),
                snapshot.funding_fee_rate,
                &splice_records,
                snapshot.has_negotiating_send,
                config,
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::kv::SpliceInCandidate;
    use crate::kv::signed;
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;

    use proptest::prelude::*;
    use tender_core::balance::SignedSplice;
    use tender_core::closing::Unlocks;
    use tender_core::fee_rate::MaxSpliceInFeeRate;
    use tender_core::splice_in::MaxSpliceInFeeShare;
    use tender_ldk_engine::bitcoin::BlockHash;
    use tender_ldk_engine::bitcoin::hashes::Hash as _;
    use tender_ldk_engine::bitcoin::secp256k1::PublicKey;
    use tender_ldk_engine::config::ChannelConfig;
    use tender_ldk_engine::lightning::ln::channel_state::{
        ChannelShutdownState, ConfirmedSpliceCandidate,
    };
    use tender_ldk_engine::lightning_types::features::{ChannelTypeFeatures, InitFeatures};
    use tender_ldk_engine::lightning_types::payment::PaymentPreimage;
    use tender_ldk_engine::{
        ChannelCounterparty, SpliceCandidate, SpliceContribution, SpliceDetails, UserChannelId,
        UserSpliceId,
    };

    use super::*;
    use crate::kv::{KvOperation, RecordedContribution};

    fn lsp() -> PublicKey {
        "02eec7245d6b7d2ccb30380bfbe2a3648cd7a942653f5aa340edcea1f283686619"
            .parse()
            .unwrap()
    }

    fn config() -> SpliceInConfig {
        SpliceInConfig {
            lsp: lsp(),
            max_splice_in_fee_rate: MaxSpliceInFeeRate::default(),
            max_splice_in_fee_share: MaxSpliceInFeeShare::default(),
        }
    }

    const TIP: u32 = 100;

    /// The report of reads no channel changed across, at `TIP`.
    fn report(
        channels: &[ChannelDetails],
        balances: &BalanceDetails,
        unspent: &[UnspentOutput],
        funding_fee_rate: FeeRate,
        splice_records: &SpliceInRecords,
        config: SpliceInConfig,
    ) -> BalanceReport {
        let sample = Sample {
            channels: channels.to_vec(),
            changed: BTreeSet::new(),
            close_needs_coins: None,
            has_open_bump_claims: false,
            settled: BTreeSet::new(),
            unspent: unspent.to_vec(),
            held: Vec::new(),
            balances: balances.clone(),
            tip: TIP,
        };
        super::report(
            &sample,
            Vec::new(),
            StuckSendAfter::default(),
            funding_fee_rate,
            splice_records,
            false,
            config,
        )
    }

    fn htlc_awaiting_preimage(channel: u8, amount_satoshis: u64) -> LightningBalance {
        LightningBalance::MaybePreimageClaimableHTLC {
            channel_id: ChannelId([channel; 32]),
            counterparty_node_id: lsp(),
            amount_satoshis,
            expiry_height: 200,
            payment_hash: PaymentHash([2; 32]),
        }
    }

    fn balances(lightning_balances: Vec<LightningBalance>) -> BalanceDetails {
        BalanceDetails {
            total_onchain_balance_sats: 0,
            spendable_onchain_balance_sats: 0,
            total_anchor_channels_reserve_sats: 0,
            total_lightning_balance_sats: 0,
            lightning_balances,
            pending_balances_from_channel_closures: Vec::new(),
        }
    }

    fn open_channel(channel: u8, outbound_capacity_msat: u64) -> ChannelDetails {
        ChannelDetails {
            channel_id: ChannelId([channel; 32]),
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
            outbound_capacity_msat,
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

    fn confirmed_utxo(tx_byte: u8, value_sats: u64, is_locked: bool) -> UnspentOutput {
        UnspentOutput {
            outpoint: OutPoint::new(Txid::from_byte_array([tx_byte; 32]), 0),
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

    fn unconfirmed_utxo(tx_byte: u8, value_sats: u64) -> UnspentOutput {
        UnspentOutput {
            outpoint: OutPoint::new(Txid::from_byte_array([tx_byte; 32]), 0),
            value_sats,
            confirmation_status: ConfirmationStatus::Unconfirmed,
            is_locked: false,
            is_internal: false,
        }
    }

    fn inbound_htlc(
        htlc_id: u64,
        amount_msat: u64,
        state: Option<InboundHTLCStateDetails>,
    ) -> InboundHTLCDetails {
        InboundHTLCDetails {
            htlc_id,
            amount_msat,
            cltv_expiry: 200,
            payment_hash: PaymentHash([2; 32]),
            state,
            is_dust: false,
        }
    }

    #[test]
    fn open_channels_are_spendable_and_their_incoming_htlcs_pending() {
        let channel = ChannelDetails {
            pending_inbound_htlcs: vec![
                inbound_htlc(
                    1,
                    3_000,
                    Some(InboundHTLCStateDetails::AwaitingRemoteRevokeToAdd),
                ),
                inbound_htlc(2, 2_250, Some(InboundHTLCStateDetails::Committed)),
                inbound_htlc(
                    3,
                    9_000,
                    Some(InboundHTLCStateDetails::AwaitingRemoteRevokeToRemoveFail),
                ),
            ],
            ..open_channel(1, 48_000_000)
        };
        let reported = report(
            &[channel],
            &balances(Vec::new()),
            &[],
            FeeRate::from_sat_per_kwu(500),
            &SpliceInRecords::default(),
            config(),
        );
        assert_eq!(
            reported,
            BalanceReport {
                balance: Balance::new([Msat(48_000_000)], [Msat(5_250)]),
                close_needs_coins: None,
                pending: vec![PendingPart::IncomingPayment {
                    amount: Msat(5_250),
                }],
                uncounted: false,
                synced: WalletSyncTimes::default(),
            }
        );
    }

    #[test]
    fn holding_cell_claim_stays_in_pending_and_in_flight_monitor_claim_is_not_double_counted() {
        let amount_msat = 49_500_000;
        let initial_spendable = 10_000_000;

        let holding_cell_channel = ChannelDetails {
            pending_inbound_htlcs: vec![inbound_htlc(
                1,
                amount_msat,
                Some(InboundHTLCStateDetails::AwaitingCommitmentToRemoveFulfill),
            )],
            ..open_channel(1, initial_spendable)
        };
        let holding_cell = report(
            &[holding_cell_channel],
            &balances(Vec::new()),
            &[],
            FeeRate::from_sat_per_kwu(500),
            &SpliceInRecords::default(),
            config(),
        );
        assert_eq!(holding_cell.balance.spendable, Msat(initial_spendable));
        assert_eq!(holding_cell.balance.pending, Msat(amount_msat));
        assert_eq!(
            holding_cell.pending,
            vec![PendingPart::IncomingPayment {
                amount: Msat(amount_msat),
            }]
        );
        assert!(!holding_cell.uncounted);

        let claimed_channel = ChannelDetails {
            pending_inbound_htlcs: vec![inbound_htlc(
                1,
                amount_msat,
                Some(InboundHTLCStateDetails::AwaitingRemoteRevokeToRemoveFulfill),
            )],
            ..open_channel(1, initial_spendable + amount_msat)
        };
        let stale_monitor = balances(vec![
            htlc_awaiting_preimage(1, amount_msat / 1_000),
            LightningBalance::ClaimableOnChannelClose {
                channel_id: ChannelId([1; 32]),
                counterparty_node_id: lsp(),
                amount_satoshis: initial_spendable / 1_000,
                transaction_fee_satoshis: 0,
                outbound_payment_htlc_rounded_msat: 0,
                outbound_forwarded_htlc_rounded_msat: 0,
                inbound_claiming_htlc_rounded_msat: 0,
                inbound_htlc_rounded_msat: 500,
            },
        ]);
        let during_async_persist = report(
            &[claimed_channel],
            &stale_monitor,
            &[],
            FeeRate::from_sat_per_kwu(500),
            &SpliceInRecords::default(),
            config(),
        );
        assert_eq!(
            during_async_persist.balance.spendable,
            Msat(initial_spendable + amount_msat)
        );
        assert_eq!(during_async_persist.balance.pending, Msat(0));
        assert_eq!(during_async_persist.pending, Vec::new());
        assert!(!during_async_persist.uncounted);
    }

    fn outbound_htlc(
        hash: u8,
        amount_msat: u64,
        state: Option<OutboundHTLCStateDetails>,
    ) -> OutboundHTLCDetails {
        OutboundHTLCDetails {
            htlc_id: Some(1),
            amount_msat,
            cltv_expiry: 200,
            payment_hash: PaymentHash([hash; 32]),
            state,
            skimmed_fee_msat: None,
            is_dust: false,
        }
    }

    #[test]
    fn an_htlc_is_in_flight_only_while_the_capacity_is_without_it_and_it_is_not_fulfilled() {
        let read = [
            None,
            Some(OutboundHTLCStateDetails::AwaitingCommitmentToRemoveSuccess),
            Some(OutboundHTLCStateDetails::AwaitingForward),
            Some(OutboundHTLCStateDetails::AwaitingRemoteRevokeToAdd),
            Some(OutboundHTLCStateDetails::AwaitingRemoteRevokeToRemoveFailure),
            Some(OutboundHTLCStateDetails::AwaitingRemoteRevokeToRemoveSuccess),
            Some(OutboundHTLCStateDetails::Committed),
        ]
        .map(|state| htlc_state(state.as_ref()));
        assert_eq!(
            read,
            [
                HtlcState::Unreadable,
                HtlcState::Settled,
                HtlcState::Settled,
                HtlcState::InFlight,
                HtlcState::Settled,
                HtlcState::Settled,
                HtlcState::InFlight,
            ]
        );
    }

    #[test]
    fn a_send_is_its_hashs_htlcs_on_open_channels_with_its_record_and_age() {
        let committed = || Some(OutboundHTLCStateDetails::Committed);
        let queued = OutboundHTLCDetails {
            htlc_id: None,
            ..outbound_htlc(
                2,
                7_000,
                Some(OutboundHTLCStateDetails::AwaitingRemoteRevokeToAdd),
            )
        };
        let open = ChannelDetails {
            pending_outbound_htlcs: vec![
                outbound_htlc(2, 5_000, committed()),
                outbound_htlc(1, 3_000, committed()),
                queued,
            ],
            ..open_channel(1, 48_000_000)
        };
        let closing = ChannelDetails {
            channel_shutdown_state: Some(ChannelShutdownState::ShutdownInitiated),
            pending_outbound_htlcs: vec![outbound_htlc(3, 9_000, committed())],
            ..open_channel(2, 48_000_000)
        };
        let age = Duration::from_secs(5);
        let found = sends(
            &[open, closing],
            |hash| {
                if hash == PaymentHash([1; 32]) {
                    SendStatus::Succeeded
                } else {
                    SendStatus::Pending
                }
            },
            || BTreeMap::from([(PaymentHash([2; 32]), age)]),
        );
        let in_flight = |msat| Htlc {
            amount: Msat(msat),
            timeout_height: 200,
            state: HtlcState::InFlight,
        };
        assert_eq!(
            found,
            [
                SendInFlight {
                    payment_hash: PaymentHash([1; 32]),
                    status: SendStatus::Succeeded,
                    age: None,
                    htlcs: vec![in_flight(3_000)],
                },
                SendInFlight {
                    payment_hash: PaymentHash([2; 32]),
                    status: SendStatus::Pending,
                    age: Some(age),
                    htlcs: vec![in_flight(5_000), in_flight(7_000)],
                },
            ]
        );
    }

    #[test]
    fn a_send_tried_again_while_the_balance_is_read_has_its_new_attempts_age() {
        let hash = PaymentHash([1; 32]);
        let channel = ChannelDetails {
            pending_outbound_htlcs: vec![outbound_htlc(
                1,
                3_000,
                Some(OutboundHTLCStateDetails::Committed),
            )],
            ..open_channel(1, 48_000_000)
        };
        let clocks = RefCell::new(BTreeMap::from([(hash, Duration::from_secs(90))]));
        let found = sends(
            &[channel],
            |hash| {
                // The retry comes just before its record is read.
                clocks.borrow_mut().insert(hash, Duration::ZERO);
                SendStatus::Pending
            },
            || clocks.borrow().clone(),
        );
        let ages: Vec<_> = found.iter().map(|send| send.age).collect();
        assert_eq!(ages, [Some(Duration::ZERO)]);
    }

    #[test]
    fn an_open_channels_outbound_claim_in_ldks_monitor_is_not_pending() {
        let htlc = LightningBalance::MaybeTimeoutClaimableHTLC {
            channel_id: ChannelId([1; 32]),
            counterparty_node_id: lsp(),
            amount_satoshis: 5,
            claimable_height: 200,
            payment_hash: PaymentHash([2; 32]),
            outbound_payment: true,
        };
        let channel = ChannelDetails {
            pending_inbound_htlcs: vec![inbound_htlc(4, 7_000, None)],
            pending_outbound_htlcs: vec![outbound_htlc(
                2,
                5_000,
                Some(OutboundHTLCStateDetails::Committed),
            )],
            ..open_channel(1, 48_000_000)
        };
        let reported = report(
            &[channel],
            &balances(vec![htlc]),
            &[],
            FeeRate::from_sat_per_kwu(500),
            &SpliceInRecords::default(),
            config(),
        );
        assert_eq!(reported.balance.pending, Msat(0));
        assert_eq!(reported.pending, Vec::new());
        assert!(!reported.uncounted);
    }

    #[test]
    fn a_closing_channel_is_left_out_and_flagged() {
        let closing = ChannelDetails {
            channel_shutdown_state: Some(ChannelShutdownState::ShutdownInitiated),
            ..open_channel(1, 48_000_000)
        };
        let reported = report(
            &[closing],
            &balances(Vec::new()),
            &[],
            FeeRate::from_sat_per_kwu(500),
            &SpliceInRecords::default(),
            config(),
        );
        assert_eq!(
            reported,
            BalanceReport {
                balance: Balance::new([], []),
                close_needs_coins: None,
                pending: Vec::new(),
                uncounted: true,
                synced: WalletSyncTimes::default(),
            }
        );
    }

    #[test]
    fn funds_of_a_channel_no_longer_listed_are_flagged() {
        let reported = report(
            &[],
            &balances(vec![htlc_awaiting_preimage(9, 5)]),
            &[],
            FeeRate::from_sat_per_kwu(500),
            &SpliceInRecords::default(),
            config(),
        );
        assert_eq!(
            reported,
            BalanceReport {
                balance: Balance::new([], []),
                close_needs_coins: None,
                pending: Vec::new(),
                uncounted: true,
                synced: WalletSyncTimes::default(),
            }
        );
    }

    /// What a channel closed with, in sats, however it closed.
    const OWED: u64 = 40_000;
    /// The block that releases a force close's output.
    const RELEASED: u32 = TIP + 1;

    fn closed() -> ChannelId {
        ChannelId([1; 32])
    }

    fn on_close() -> LightningBalance {
        LightningBalance::ClaimableOnChannelClose {
            channel_id: closed(),
            counterparty_node_id: lsp(),
            amount_satoshis: OWED,
            transaction_fee_satoshis: 0,
            outbound_payment_htlc_rounded_msat: 0,
            outbound_forwarded_htlc_rounded_msat: 0,
            inbound_claiming_htlc_rounded_msat: 0,
            inbound_htlc_rounded_msat: 0,
        }
    }

    fn confirming(source: BalanceSource) -> LightningBalance {
        LightningBalance::ClaimableAwaitingConfirmations {
            channel_id: closed(),
            counterparty_node_id: lsp(),
            amount_satoshis: OWED,
            confirmation_height: RELEASED,
            source,
        }
    }

    fn unswept() -> PendingSweepBalance {
        PendingSweepBalance::PendingBroadcast {
            channel_id: Some(closed()),
            amount_satoshis: OWED,
            hold: None,
        }
    }

    fn sweeping() -> PendingSweepBalance {
        PendingSweepBalance::BroadcastAwaitingConfirmation {
            channel_id: Some(closed()),
            latest_broadcast_height: RELEASED,
            latest_spending_txid: Txid::from_byte_array([9; 32]),
            amount_satoshis: OWED,
        }
    }

    fn sweep_confirmed() -> PendingSweepBalance {
        PendingSweepBalance::AwaitingThresholdConfirmations {
            channel_id: Some(closed()),
            latest_spending_txid: Txid::from_byte_array([9; 32]),
            confirmation_hash: BlockHash::from_byte_array([3; 32]),
            confirmation_height: TIP,
            amount_satoshis: OWED,
        }
    }

    /// What the node holds at one moment of a close.
    #[derive(Clone, Debug)]
    struct Stage {
        listed: Option<ChannelShutdownState>,
        monitor: Option<LightningBalance>,
        sweep: Option<PendingSweepBalance>,
        payout: Option<UnspentOutput>,
        /// Whether the on-chain wallet has the payout's transaction confirmed.
        settled: bool,
        tip: u32,
    }

    fn stage(listed: Option<ChannelShutdownState>, monitor: Option<LightningBalance>) -> Stage {
        Stage {
            listed,
            monitor,
            sweep: None,
            payout: None,
            settled: false,
            tip: TIP,
        }
    }

    fn open() -> Stage {
        stage(
            Some(ChannelShutdownState::NotShuttingDown),
            Some(on_close()),
        )
    }

    fn seen(stage: Stage) -> Stage {
        Stage {
            payout: Some(unconfirmed_utxo(9, OWED)),
            ..stage
        }
    }

    fn confirmed(stage: Stage) -> Stage {
        Stage {
            payout: Some(confirmed_utxo(9, OWED, false)),
            settled: true,
            ..stage
        }
    }

    /// Nothing holds the funds: LDK released them, and what takes them next has not yet.
    fn released() -> Stage {
        Stage {
            tip: RELEASED,
            ..stage(None, None)
        }
    }

    /// From an output's release through its sweep, to the on-chain wallet's coins.
    fn sweep_stages() -> Vec<Stage> {
        let swept = |sweep| Stage {
            sweep: Some(sweep),
            ..released()
        };
        vec![
            released(),
            swept(unswept()),
            swept(sweeping()),
            seen(swept(sweeping())),
            confirmed(swept(sweeping())),
            confirmed(swept(sweep_confirmed())),
        ]
    }

    fn force_closed(source: BalanceSource) -> Vec<Stage> {
        let confirming = stage(None, Some(confirming(source)));
        let at_release = Stage {
            tip: RELEASED,
            ..confirming.clone()
        };
        [
            open(),
            stage(None, Some(on_close())),
            confirming,
            at_release,
        ]
        .into_iter()
        .chain(sweep_stages())
        .collect()
    }

    /// A close whose signature the wallet gave before a disconnect: LDK lists the channel as
    /// resolving HTLCs while the LSP's broadcast of it reaches the on-chain wallet.
    fn closed_while_listed() -> Vec<Stage> {
        let listed = |state| stage(Some(state), Some(on_close()));
        let resolving = listed(ChannelShutdownState::ResolvingHTLCs);
        let unlisted = stage(None, Some(on_close()));
        let coop = stage(None, Some(confirming(BalanceSource::CoopClose)));
        vec![
            open(),
            listed(ChannelShutdownState::NegotiatingClosingFee),
            resolving.clone(),
            seen(resolving),
            seen(unlisted),
            confirmed(coop),
        ]
    }

    /// A justice claim: LDK pays the on-chain wallet directly, with no sweep.
    fn paid_directly() -> Vec<Stage> {
        let claim = stage(
            None,
            Some(confirming(BalanceSource::CounterpartyForceClosed)),
        );
        vec![
            open(),
            stage(None, Some(on_close())),
            claim,
            released(),
            confirmed(released()),
        ]
    }

    /// A node a close moves through as its calls are made, beside a channel that stays open.
    struct Moving {
        stages: Vec<Stage>,
        at: Cell<usize>,
        /// How many stages pass before each read; none once it runs out.
        steps: RefCell<VecDeque<usize>>,
        /// The stages the last read of the balances saw the monitor and the sweeper at.
        balances_at: Cell<(usize, usize)>,
    }

    /// The open channel's capacity, in msat.
    const OTHER: u64 = 1_000_000;

    impl Moving {
        fn new(stages: Vec<Stage>, steps: impl IntoIterator<Item = usize>) -> Self {
            Self {
                stages,
                at: Cell::new(0),
                steps: RefCell::new(steps.into_iter().collect()),
                balances_at: Cell::new((0, 0)),
            }
        }

        fn read(&self) -> (usize, &Stage) {
            let step = self.steps.borrow_mut().pop_front().unwrap_or(0);
            let at = (self.at.get() + step).min(self.stages.len() - 1);
            self.at.set(at);
            (at, &self.stages[at])
        }

        fn reported(&self) -> BalanceReport {
            super::report(
                &settled_sample(self),
                Vec::new(),
                StuckSendAfter::default(),
                FeeRate::from_sat_per_kwu(500),
                &SpliceInRecords::default(),
                false,
                config(),
            )
        }
    }

    impl Reads for Moving {
        fn bump_claims_open(&self) -> bool {
            false
        }

        fn close_bump_status(&self) -> Option<CloseFundingNeeded> {
            None
        }

        fn channels(&self) -> Vec<ChannelDetails> {
            let listed = self.read().1.listed.map(|state| ChannelDetails {
                channel_shutdown_state: Some(state),
                ..open_channel(1, OWED * 1_000)
            });
            listed.into_iter().chain([open_channel(2, OTHER)]).collect()
        }

        fn settled(&self) -> BTreeSet<Txid> {
            let settled = self.read().1.settled;
            settled
                .then(|| Txid::from_byte_array([9; 32]))
                .into_iter()
                .collect()
        }

        fn unspent(&self) -> Vec<UnspentOutput> {
            self.read().1.payout.clone().into_iter().collect()
        }

        fn held(&self) -> Vec<OutPoint> {
            Vec::new()
        }

        fn balances(&self) -> BalanceDetails {
            let (monitor_at, monitor) = self.read();
            let (sweeper_at, sweeper) = self.read();
            self.balances_at.set((monitor_at, sweeper_at));
            BalanceDetails {
                pending_balances_from_channel_closures: sweeper.sweep.clone().into_iter().collect(),
                ..balances(monitor.monitor.clone().into_iter().collect())
            }
        }

        fn tip(&self) -> u32 {
            self.read().1.tip
        }
    }

    /// The balance as `stage` stands, with nothing moving.
    fn at_rest(stage: Stage) -> BalanceReport {
        Moving::new(vec![stage], []).reported()
    }

    fn closing_part(unlocks: Unlocks) -> PendingPart<Txid, ChannelId, PaymentHash> {
        PendingPart::Closing {
            amount: Msat(OWED * 1_000),
            channel: closed(),
            unlocks,
        }
    }

    #[test]
    fn the_wallets_force_close_is_closing_until_its_output_is_swept() {
        let stages = force_closed(BalanceSource::HolderForceClosed);
        let pending: Vec<_> = stages
            .into_iter()
            .map(at_rest)
            .map(|report| (report.pending, report.uncounted))
            .collect();
        let txid = Txid::from_byte_array([9; 32]);
        let amount = Msat(OWED * 1_000);
        assert_eq!(
            pending,
            [
                (vec![], false),
                (vec![], true),
                (vec![closing_part(Unlocks::AtHeight(RELEASED))], false),
                (vec![], true),
                (vec![], false),
                (vec![closing_part(Unlocks::Released { held: None })], false),
                (vec![], true),
                (vec![PendingPart::Unconfirmed { amount, txid }], true),
                (vec![PendingPart::Waiting { amount }], false),
                (vec![PendingPart::Waiting { amount }], false),
            ]
        );
    }

    #[test]
    fn a_listed_closing_channel_is_uncounted_in_every_state_whether_or_not_its_payout_is_seen() {
        for state in [
            ChannelShutdownState::NegotiatingClosingFee,
            ChannelShutdownState::ResolvingHTLCs,
            ChannelShutdownState::ShutdownComplete,
            ChannelShutdownState::ShutdownInitiated,
        ] {
            let listed = stage(Some(state), Some(on_close()));
            let unseen = at_rest(listed.clone());
            assert_eq!(unseen.balance, Balance::new([Msat(OTHER)], []), "{state:?}");
            assert!(unseen.uncounted, "{state:?}");
            let payout = at_rest(seen(listed));
            assert_eq!(
                payout.balance,
                Balance::new([Msat(OTHER)], [Msat(OWED * 1_000)]),
                "{state:?}"
            );
            assert!(payout.uncounted, "{state:?}");
        }
    }

    #[test]
    fn a_closed_channels_funds_the_on_chain_wallet_may_hold_are_uncounted() {
        let (channel_id, counterparty_node_id, amount_satoshis) = (closed(), lsp(), OWED);
        let payment_hash = PaymentHash([2; 32]);
        let monitored = [
            confirming(BalanceSource::CoopClose),
            confirming(BalanceSource::CounterpartyForceClosed),
            confirming(BalanceSource::Htlc),
            on_close(),
            LightningBalance::ContentiousClaimable {
                channel_id,
                counterparty_node_id,
                amount_satoshis,
                timeout_height: RELEASED,
                payment_hash,
                payment_preimage: PaymentPreimage([3; 32]),
            },
            LightningBalance::CounterpartyRevokedOutputClaimable {
                channel_id,
                counterparty_node_id,
                amount_satoshis,
            },
            htlc_awaiting_preimage(1, OWED),
            LightningBalance::MaybeTimeoutClaimableHTLC {
                channel_id,
                counterparty_node_id,
                amount_satoshis,
                claimable_height: RELEASED,
                payment_hash,
                outbound_payment: true,
            },
        ]
        .map(|balance| stage(None, Some(balance)));
        let swept = [
            sweeping(),
            sweep_confirmed(),
            PendingSweepBalance::PendingBroadcast {
                channel_id: None,
                amount_satoshis,
                hold: None,
            },
        ]
        .map(|sweep| Stage {
            sweep: Some(sweep),
            ..stage(None, None)
        });
        for stage in monitored.into_iter().chain(swept) {
            let reported = at_rest(stage.clone());
            assert_eq!(reported.pending, [], "{stage:?}");
            assert!(reported.uncounted, "{stage:?}");
        }
    }

    #[test]
    fn a_confirmed_sweep_is_not_uncounted_once_its_coins_are_spent() {
        let stages = sweep_stages();
        let spent = stages.last().cloned().map(|stage| Stage {
            payout: None,
            ..stage
        });
        let reported = at_rest(spent.unwrap());
        assert_eq!(reported.pending, []);
        assert!(!reported.uncounted);
    }

    #[test]
    fn a_sweep_that_confirms_between_the_reads_is_never_missed_in_silence() {
        let last = sweep_stages().pop().unwrap();
        let before = Stage {
            payout: None,
            settled: false,
            ..last.clone()
        };
        // Confirmed after the second read, which asks what settled and must not read the coins.
        let reported = Moving::new(vec![before, last], [0, 0, 1]).reported();
        assert_eq!(
            reported.pending,
            [PendingPart::Waiting {
                amount: Msat(OWED * 1_000)
            }]
        );
        assert!(reported.uncounted);
    }

    #[test]
    fn a_channel_that_closes_between_the_reads_is_read_again_and_its_payout_counted_once() {
        let stages = vec![open(), seen(stage(None, Some(on_close())))];
        // Open at the first read, closed with its payout seen by the second.
        let reported = Moving::new(stages, [0, 1]).reported();
        assert_eq!(
            reported.balance,
            Balance::new([Msat(OTHER)], [Msat(OWED * 1_000)])
        );
        assert!(reported.uncounted);
    }

    #[test]
    fn a_channel_that_changes_across_every_sample_is_left_out_and_flagged() {
        let flapping = [
            ChannelShutdownState::NotShuttingDown,
            ChannelShutdownState::ResolvingHTLCs,
        ]
        .map(|state| stage(Some(state), Some(on_close())));
        let stages: Vec<Stage> = flapping.into_iter().cycle().take(6).collect();
        // Each sample: channels, settled, unspent, monitor, sweeper, tip, channels.
        let steps = [0, 0, 0, 0, 0, 0, 1]
            .into_iter()
            .chain([1, 0, 0, 0, 0, 0, 1].repeat(2));
        let moving = Moving::new(stages, steps);
        assert_eq!(
            moving.reported(),
            BalanceReport {
                balance: Balance::new([Msat(OTHER)], []),
                close_needs_coins: None,
                pending: Vec::new(),
                uncounted: true,
                synced: WalletSyncTimes::default(),
            }
        );
        assert_eq!(moving.at.get(), 5);
    }

    proptest! {
        /// Spec 03, The balance: however the close moves between the reads, its funds are never
        /// counted twice, and are missed in silence only between LDK's release of them and what
        /// takes them next.
        #[test]
        fn a_closes_funds_are_counted_at_most_once_and_missed_only_with_a_flag_or_in_the_gap(
            (stages, gap) in prop_oneof![
                Just((force_closed(BalanceSource::HolderForceClosed), Some(4))),
                Just((force_closed(BalanceSource::CounterpartyForceClosed), Some(4))),
                Just((closed_while_listed(), None)),
                Just((paid_directly(), Some(3))),
            ],
            start in 0..10_usize,
            steps in proptest::collection::vec(prop_oneof![4 => Just(0_usize), 2 => Just(1), 1 => Just(2)], 21),
        ) {
            let moving = Moving::new(stages, steps);
            moving.at.set(start.min(moving.stages.len() - 1));
            let reported = moving.reported();
            let total = reported.balance.spendable.0 + reported.balance.pending.0 - OTHER;
            prop_assert!(total == 0 || total == OWED * 1_000, "{:?}", reported);
            if total == 0 && !reported.uncounted {
                let (monitor, sweeper) = moving.balances_at.get();
                prop_assert!(gap.is_some_and(|gap| monitor >= gap), "{:?}", reported);
                prop_assert!(moving.stages[sweeper].sweep.is_none());
            }
        }
    }

    #[test]
    fn on_chain_coins_are_pending_with_their_reason_and_not_uncounted() {
        let unconf_txid = Txid::from_byte_array([0x10; 32]);
        let reported = report(
            &[],
            &BalanceDetails {
                total_onchain_balance_sats: 60_000,
                spendable_onchain_balance_sats: 50_000,
                ..balances(Vec::new())
            },
            &[
                unconfirmed_utxo(0x10, 10_000),
                confirmed_utxo(0x11, 50_000, false),
            ],
            FeeRate::from_sat_per_kwu(500),
            &SpliceInRecords::default(),
            config(),
        );
        assert_eq!(reported.balance.pending, Msat(60_000_000));
        assert_eq!(
            reported.pending,
            vec![
                PendingPart::Unconfirmed {
                    amount: Msat(10_000_000),
                    txid: unconf_txid,
                },
                PendingPart::NoChannel {
                    amount: Msat(50_000_000),
                },
            ]
        );
        assert!(!reported.uncounted);
    }

    #[test]
    fn live_splice_in_with_record_is_splicing_and_confirms_from_confirmed_candidate() {
        let id = UserSpliceId(7);
        let txid = Txid::from_byte_array([0xaa; 32]);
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
                    status: SpliceCandidateStatus::Negotiated {
                        txid,
                        new_channel_value_satoshis: 99_565,
                    },
                }],
                confirmed_candidate: Some(ConfirmedSpliceCandidate {
                    txid,
                    confirmations: 1,
                    confirmations_required: 1,
                    splice_locked_sent: true,
                }),
                received_splice_locked_txid: None,
            }),
            ..open_channel(1, 49_500_000)
        };
        let records = SpliceInRecords {
            records: vec![SpliceInRecord {
                user_splice_id: id,
                rate: FeeRate::from_sat_per_kwu(500),
                contribution: Some(RecordedContribution {
                    added: Sat(49_565),
                    fee: Sat(435),
                }),
                state: signed(txid),
            }],
            undecodable: 0,
        };
        let reported = report(
            &[channel],
            &balances(Vec::new()),
            &[confirmed_utxo(0x20, 50_000, true)],
            FeeRate::from_sat_per_kwu(500),
            &records,
            config(),
        );
        assert_eq!(reported.balance.spendable, Msat(49_500_000));
        assert_eq!(reported.balance.pending, Msat(49_565_000));
        assert_eq!(
            reported.pending,
            vec![PendingPart::Splicing {
                amount: Msat(49_565_000),
                signed: Some(SignedSplice {
                    txid,
                    confirmations: 1,
                }),
            }]
        );
        assert!(!reported.uncounted);
    }

    #[test]
    fn missing_or_undecodable_splice_in_record_flags_uncounted() {
        let id = UserSpliceId(8);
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
                    status: SpliceCandidateStatus::WaitingOnQuiescence,
                }],
                confirmed_candidate: None,
                received_splice_locked_txid: None,
            }),
            ..open_channel(1, 49_500_000)
        };
        let missing = report(
            &[channel],
            &balances(Vec::new()),
            &[],
            FeeRate::from_sat_per_kwu(500),
            &SpliceInRecords::default(),
            config(),
        );
        assert_eq!(missing.pending, Vec::new());
        assert!(missing.uncounted);

        let undecodable = report(
            &[open_channel(1, 49_500_000)],
            &balances(Vec::new()),
            &[],
            FeeRate::from_sat_per_kwu(500),
            &SpliceInRecords {
                records: Vec::new(),
                undecodable: 1,
            },
            config(),
        );
        assert!(undecodable.uncounted);
    }

    fn negotiated_splice_in(
        id: UserSpliceId,
        txid: Txid,
        amount_sats: u64,
        estimated_fee_sats: u64,
        feerate_sat_per_kwu: u64,
    ) -> SpliceCandidate {
        SpliceCandidate {
            contribution: Some(SpliceContribution {
                parameters: SpliceParameters::In { amount_sats },
                estimated_fee_sats,
                feerate_sat_per_kwu,
                user_splice_id: Some(id),
            }),
            status: SpliceCandidateStatus::Negotiated {
                txid,
                new_channel_value_satoshis: 50_000 + amount_sats,
            },
        }
    }

    #[test]
    fn rbf_splice_in_candidates_collapse_to_one_part_using_chosen_rounds_amount() {
        let id = UserSpliceId(9);
        let first_txid = Txid::from_byte_array([0xb1; 32]);
        let second_txid = Txid::from_byte_array([0xb2; 32]);
        let candidates = vec![
            negotiated_splice_in(id, first_txid, 49_565, 435, 500),
            negotiated_splice_in(id, second_txid, 49_120, 880, 1_000),
        ];
        let records = SpliceInRecords {
            records: vec![SpliceInRecord {
                user_splice_id: id,
                rate: FeeRate::from_sat_per_kwu(500),
                contribution: Some(RecordedContribution {
                    added: Sat(49_565),
                    fee: Sat(435),
                }),
                state: signed(first_txid),
            }],
            undecodable: 0,
        };
        let run = |confirmed_candidate| {
            let channel = ChannelDetails {
                splice_details: Some(SpliceDetails {
                    candidates: candidates.clone(),
                    confirmed_candidate,
                    received_splice_locked_txid: None,
                }),
                ..open_channel(1, 49_500_000)
            };
            report(
                &[channel],
                &balances(Vec::new()),
                &[confirmed_utxo(0x21, 50_000, true)],
                FeeRate::from_sat_per_kwu(500),
                &records,
                config(),
            )
        };

        let latest = run(None);
        assert_eq!(latest.balance.pending, Msat(49_120_000));
        assert_eq!(
            latest.pending,
            vec![PendingPart::Splicing {
                amount: Msat(49_120_000),
                signed: Some(SignedSplice {
                    txid: second_txid,
                    confirmations: 0,
                }),
            }]
        );
        assert!(!latest.uncounted);

        let confirmed = run(Some(ConfirmedSpliceCandidate {
            txid: first_txid,
            confirmations: 2,
            confirmations_required: 2,
            splice_locked_sent: true,
        }));
        assert_eq!(confirmed.balance.pending, Msat(49_565_000));
        assert_eq!(
            confirmed.pending,
            vec![PendingPart::Splicing {
                amount: Msat(49_565_000),
                signed: Some(SignedSplice {
                    txid: first_txid,
                    confirmations: 2,
                }),
            }]
        );
        assert!(!confirmed.uncounted);
    }

    #[test]
    fn in_flight_rbf_round_keeps_previous_signed_splice_txid() {
        let id = UserSpliceId(11);
        let first_txid = Txid::from_byte_array([0xb3; 32]);
        let second_txid = Txid::from_byte_array([0xb4; 32]);
        let records = SpliceInRecords {
            records: vec![SpliceInRecord {
                user_splice_id: id,
                rate: FeeRate::from_sat_per_kwu(500),
                contribution: Some(RecordedContribution {
                    added: Sat(49_565),
                    fee: Sat(435),
                }),
                state: signed(first_txid),
            }],
            undecodable: 0,
        };
        let channel = ChannelDetails {
            splice_details: Some(SpliceDetails {
                candidates: vec![
                    negotiated_splice_in(id, first_txid, 49_565, 435, 500),
                    SpliceCandidate {
                        contribution: Some(SpliceContribution {
                            parameters: SpliceParameters::In {
                                amount_sats: 49_000,
                            },
                            estimated_fee_sats: 1_000,
                            feerate_sat_per_kwu: 1_200,
                            user_splice_id: Some(id),
                        }),
                        status: SpliceCandidateStatus::AwaitingSignatures {
                            is_initiator: true,
                            funding_feerate_sat_per_1000_weight: 1_200,
                            new_channel_value_satoshis: 99_000,
                            txid: second_txid,
                        },
                    },
                ],
                confirmed_candidate: None,
                received_splice_locked_txid: None,
            }),
            ..open_channel(1, 49_500_000)
        };
        let reported = report(
            &[channel],
            &balances(Vec::new()),
            &[confirmed_utxo(0x21, 50_000, true)],
            FeeRate::from_sat_per_kwu(500),
            &records,
            config(),
        );
        assert_eq!(
            reported.pending,
            vec![PendingPart::Splicing {
                amount: Msat(49_565_000),
                signed: Some(SignedSplice {
                    txid: first_txid,
                    confirmations: 0,
                }),
            }]
        );
    }

    #[test]
    fn a_splice_under_an_unknown_id_is_matched_by_any_candidate_on_record() {
        let (first_txid, latest_txid) = (
            Txid::from_byte_array([0xb5; 32]),
            Txid::from_byte_array([0xb6; 32]),
        );
        let records = SpliceInRecords {
            records: vec![SpliceInRecord {
                user_splice_id: UserSpliceId(12),
                rate: FeeRate::from_sat_per_kwu(500),
                contribution: None,
                state: SpliceInRecordState::Signed {
                    candidates: [first_txid, latest_txid]
                        .map(|txid| SpliceInCandidate {
                            txid,
                            contribution: None,
                        })
                        .to_vec(),
                },
            }],
            undecodable: 0,
        };
        let channel = ChannelDetails {
            splice_details: Some(SpliceDetails {
                candidates: vec![negotiated_splice_in(
                    UserSpliceId(99),
                    first_txid,
                    49_565,
                    435,
                    500,
                )],
                confirmed_candidate: None,
                received_splice_locked_txid: None,
            }),
            ..open_channel(1, 49_500_000)
        };
        let reported = report(
            &[channel],
            &balances(Vec::new()),
            &[confirmed_utxo(0x21, 50_000, true)],
            FeeRate::from_sat_per_kwu(500),
            &records,
            config(),
        );
        assert!(!reported.uncounted, "{reported:?}");
        assert_eq!(
            reported.pending,
            vec![PendingPart::Splicing {
                amount: Msat(49_565_000),
                signed: Some(SignedSplice {
                    txid: first_txid,
                    confirmations: 0,
                }),
            }]
        );
    }

    /// The report of one open channel beside `unspent`, of which `held` are held.
    fn report_holding(
        channel: ChannelDetails,
        unspent: &[UnspentOutput],
        held: &[&UnspentOutput],
        splice_records: &SpliceInRecords,
    ) -> BalanceReport {
        let sample = Sample {
            channels: vec![channel],
            changed: BTreeSet::new(),
            close_needs_coins: None,
            has_open_bump_claims: false,
            settled: BTreeSet::new(),
            unspent: unspent.to_vec(),
            held: held.iter().map(|output| output.outpoint).collect(),
            balances: balances(Vec::new()),
            tip: TIP,
        };
        super::report(
            &sample,
            Vec::new(),
            StuckSendAfter::default(),
            FeeRate::from_sat_per_kwu(500),
            splice_records,
            false,
            config(),
        )
    }

    #[test]
    fn a_held_coin_is_uncounted_and_never_part_of_a_negotiating_splice_in() {
        let negotiating = SpliceInRecords {
            records: vec![SpliceInRecord {
                user_splice_id: UserSpliceId(10),
                rate: FeeRate::from_sat_per_kwu(500),
                contribution: None,
                state: SpliceInRecordState::Negotiating,
            }],
            undecodable: 0,
        };
        let held = confirmed_utxo(0x30, 30_000, true);
        let reserved = confirmed_utxo(0x31, 20_000, true);
        let beside_a_reservation = report_holding(
            open_channel(1, 49_500_000),
            &[held.clone(), reserved],
            &[&held],
            &negotiating,
        );
        assert_eq!(
            beside_a_reservation.pending,
            vec![PendingPart::Splicing {
                amount: Msat(20_000_000),
                signed: None,
            }]
        );
        assert!(beside_a_reservation.uncounted);

        let alone = report_holding(
            open_channel(1, 49_500_000),
            std::slice::from_ref(&held),
            &[&held],
            &negotiating,
        );
        assert_eq!(alone.pending, Vec::new());
        assert!(alone.uncounted);
    }

    #[test]
    fn a_held_coin_beside_a_live_splice_in_is_uncounted() {
        let id = UserSpliceId(7);
        let contribution = SpliceContribution {
            parameters: SpliceParameters::In {
                amount_sats: 49_565,
            },
            estimated_fee_sats: 435,
            feerate_sat_per_kwu: 500,
            user_splice_id: Some(id),
        };
        let channel = ChannelDetails {
            splice_details: Some(SpliceDetails {
                candidates: vec![SpliceCandidate {
                    status: SpliceCandidateStatus::AwaitingSignatures {
                        is_initiator: true,
                        funding_feerate_sat_per_1000_weight: 500,
                        new_channel_value_satoshis: 99_565,
                        txid: Txid::from_byte_array([4; 32]),
                    },
                    contribution: Some(contribution),
                }],
                confirmed_candidate: None,
                received_splice_locked_txid: None,
            }),
            ..open_channel(1, 49_500_000)
        };
        let records = SpliceInRecords {
            records: vec![SpliceInRecord {
                user_splice_id: id,
                rate: FeeRate::from_sat_per_kwu(500),
                contribution: None,
                state: SpliceInRecordState::Negotiating,
            }],
            undecodable: 0,
        };
        let held = confirmed_utxo(0x30, 30_000, true);
        let without = report_holding(channel.clone(), std::slice::from_ref(&held), &[], &records);
        assert!(!without.uncounted);
        let with = report_holding(channel, std::slice::from_ref(&held), &[&held], &records);
        assert_eq!(with.pending, without.pending);
        assert!(with.uncounted);
    }

    #[test]
    fn a_held_outpoint_already_spent_is_not_uncounted() {
        let spent = confirmed_utxo(0x30, 30_000, true);
        let reported = report_holding(
            open_channel(1, 49_500_000),
            &[],
            &[&spent],
            &SpliceInRecords::default(),
        );
        assert!(!reported.uncounted);
    }

    #[test]
    fn locked_confirmed_coins_without_a_live_candidate_are_splicing_or_uncounted() {
        let negotiating = SpliceInRecords {
            records: vec![SpliceInRecord {
                user_splice_id: UserSpliceId(10),
                rate: FeeRate::from_sat_per_kwu(500),
                contribution: None,
                state: SpliceInRecordState::Negotiating,
            }],
            undecodable: 0,
        };
        let while_negotiating = report(
            &[open_channel(1, 49_500_000)],
            &balances(Vec::new()),
            &[
                confirmed_utxo(0x30, 30_000, true),
                confirmed_utxo(0x31, 20_000, true),
            ],
            FeeRate::from_sat_per_kwu(500),
            &negotiating,
            config(),
        );
        assert_eq!(while_negotiating.balance.pending, Msat(50_000_000));
        assert_eq!(
            while_negotiating.pending,
            vec![PendingPart::Splicing {
                amount: Msat(50_000_000),
                signed: None,
            }]
        );
        assert!(!while_negotiating.uncounted);

        let awaiting_unlock = report(
            &[open_channel(1, 49_500_000)],
            &balances(Vec::new()),
            &[confirmed_utxo(0x32, 50_000, true)],
            FeeRate::from_sat_per_kwu(500),
            &SpliceInRecords::default(),
            config(),
        );
        assert_eq!(awaiting_unlock.balance.pending, Msat(0));
        assert_eq!(awaiting_unlock.pending, Vec::new());
        assert!(awaiting_unlock.uncounted);

        let locked_unconfirmed = UnspentOutput {
            is_locked: true,
            ..unconfirmed_utxo(0x33, 25_000)
        };
        let unconfirmed_locked = report(
            &[open_channel(1, 49_500_000)],
            &balances(Vec::new()),
            &[locked_unconfirmed],
            FeeRate::from_sat_per_kwu(500),
            &negotiating,
            config(),
        );
        assert!(unconfirmed_locked.uncounted);
    }

    /// A node whose monitor force-closes, or not, as the channels are first listed.
    struct ClosesWhileListed {
        channels: Vec<ChannelDetails>,
        closes: bool,
        listed: Cell<bool>,
    }

    impl Reads for ClosesWhileListed {
        fn channels(&self) -> Vec<ChannelDetails> {
            self.listed.set(true);
            self.channels.clone()
        }

        fn bump_claims_open(&self) -> bool {
            self.closes && self.listed.get()
        }

        fn close_bump_status(&self) -> Option<CloseFundingNeeded> {
            None
        }

        fn settled(&self) -> BTreeSet<Txid> {
            BTreeSet::new()
        }

        fn unspent(&self) -> Vec<UnspentOutput> {
            vec![confirmed_utxo(0x20, 50_000, false)]
        }

        fn held(&self) -> Vec<OutPoint> {
            Vec::new()
        }

        fn balances(&self) -> BalanceDetails {
            balances(Vec::new())
        }

        fn tip(&self) -> u32 {
            TIP
        }
    }

    #[test]
    fn coins_wait_while_a_claim_that_appears_during_the_channel_listing_is_open() {
        // Over the fee-rate limit, so a ready channel and a busy one differ.
        let pending = |channels, closes| {
            let node = ClosesWhileListed {
                channels,
                closes,
                listed: Cell::new(false),
            };
            super::report(
                &settled_sample(&node),
                Vec::new(),
                StuckSendAfter::default(),
                FeeRate::from_sat_per_kwu(1_000_000),
                &SpliceInRecords::default(),
                false,
                config(),
            )
            .pending
        };
        let amount = Msat(50_000_000);
        let usable = vec![open_channel(1, OTHER)];
        assert_eq!(
            pending(usable.clone(), true),
            vec![PendingPart::Waiting { amount }]
        );
        assert!(matches!(
            pending(usable, false).as_slice(),
            [PendingPart::FeeOverLimit { .. }]
        ));
        assert_eq!(
            pending(Vec::new(), true),
            vec![PendingPart::NoChannel { amount }]
        );
    }

    /// A node whose splice-in starts, coin locked and candidate added, right after the first read.
    struct SpliceInStarts {
        started: Cell<bool>,
        candidate: SpliceCandidate,
    }

    impl Reads for SpliceInStarts {
        fn bump_claims_open(&self) -> bool {
            false
        }

        fn close_bump_status(&self) -> Option<CloseFundingNeeded> {
            None
        }

        fn channels(&self) -> Vec<ChannelDetails> {
            let splice_details = self.started.replace(true).then(|| SpliceDetails {
                candidates: vec![self.candidate.clone()],
                confirmed_candidate: None,
                received_splice_locked_txid: None,
            });
            vec![ChannelDetails {
                splice_details,
                ..open_channel(1, OTHER)
            }]
        }

        fn settled(&self) -> BTreeSet<Txid> {
            self.started.set(true);
            BTreeSet::new()
        }

        fn unspent(&self) -> Vec<UnspentOutput> {
            vec![confirmed_utxo(0x20, 50_000, self.started.replace(true))]
        }

        fn held(&self) -> Vec<OutPoint> {
            self.started.set(true);
            Vec::new()
        }

        fn balances(&self) -> BalanceDetails {
            self.started.set(true);
            balances(Vec::new())
        }

        fn tip(&self) -> u32 {
            self.started.set(true);
            TIP
        }
    }

    #[test]
    fn a_splice_in_that_starts_between_the_reads_has_its_coins_counted_once() {
        let id = UserSpliceId(7);
        let contribution = SpliceContribution {
            parameters: SpliceParameters::In {
                amount_sats: 49_565,
            },
            estimated_fee_sats: 435,
            feerate_sat_per_kwu: 500,
            user_splice_id: Some(id),
        };
        let node = SpliceInStarts {
            started: Cell::new(false),
            candidate: SpliceCandidate {
                contribution: Some(contribution),
                status: SpliceCandidateStatus::Negotiated {
                    txid: Txid::from_byte_array([0xaa; 32]),
                    new_channel_value_satoshis: 99_565,
                },
            },
        };
        let records = SpliceInRecords {
            records: vec![SpliceInRecord {
                user_splice_id: id,
                rate: FeeRate::from_sat_per_kwu(500),
                contribution: None,
                state: SpliceInRecordState::Negotiating,
            }],
            undecodable: 0,
        };
        let reported = super::report(
            &settled_sample(&node),
            Vec::new(),
            StuckSendAfter::default(),
            FeeRate::from_sat_per_kwu(500),
            &records,
            false,
            config(),
        );
        assert_eq!(
            reported.pending,
            [PendingPart::Splicing {
                amount: Msat(50_000_000),
                signed: None,
            }]
        );
        assert!(!reported.uncounted);
    }

    #[test]
    fn each_balance_error_reports_its_kind() {
        assert_eq!(
            BalanceError::Shutdown(crate::cancelled()).kind(),
            ErrorKind::Transient
        );
        assert_eq!(
            BalanceError::Kv(KvError::Io {
                operation: Box::new(KvOperation::List {
                    primary: "tender".to_string(),
                    secondary: "splice_ins".to_string(),
                }),
                source: std::io::Error::other("disk"),
            })
            .kind(),
            ErrorKind::Internal
        );
    }

    #[test]
    fn an_onchain_send_puts_confirmed_coins_in_waiting_without_uncounted() {
        let coin = confirmed_utxo(1, 50_000, false);
        let sample = Sample {
            channels: vec![open_channel(1, 100_000_000)],
            changed: BTreeSet::new(),
            close_needs_coins: None,
            has_open_bump_claims: false,
            settled: BTreeSet::new(),
            unspent: vec![coin.clone()],
            held: Vec::new(),
            balances: balances(Vec::new()),
            tip: TIP,
        };
        let from_record = super::report(
            &sample,
            Vec::new(),
            StuckSendAfter::default(),
            FeeRate::from_sat_per_kwu(500),
            &SpliceInRecords::default(),
            true,
            config(),
        );
        assert_eq!(
            from_record.pending,
            [PendingPart::Waiting {
                amount: Msat(50_000_000),
            }]
        );
        assert!(!from_record.uncounted);

        let splice_out_candidate = SpliceCandidate {
            contribution: Some(SpliceContribution {
                parameters: SpliceParameters::Out { outputs: vec![] },
                estimated_fee_sats: 400,
                feerate_sat_per_kwu: 500,
                user_splice_id: Some(UserSpliceId(9)),
            }),
            status: SpliceCandidateStatus::Negotiated {
                txid: Txid::from_byte_array([0xee; 32]),
                new_channel_value_satoshis: 60_000,
            },
        };
        let with_candidate = ChannelDetails {
            splice_details: Some(SpliceDetails {
                candidates: vec![splice_out_candidate],
                confirmed_candidate: None,
                received_splice_locked_txid: None,
            }),
            ..open_channel(1, 100_000_000)
        };
        let from_ldk = report(
            &[with_candidate],
            &balances(Vec::new()),
            &[coin],
            FeeRate::from_sat_per_kwu(500),
            &SpliceInRecords::default(),
            config(),
        );
        assert_eq!(
            from_ldk.pending,
            [PendingPart::Waiting {
                amount: Msat(50_000_000),
            }]
        );
        assert!(!from_ldk.uncounted);
    }

    #[test]
    fn close_needs_coins_is_read_after_bump_claims_and_before_settled_and_propagated() {
        struct Recording {
            calls: RefCell<Vec<&'static str>>,
            need: Option<CloseFundingNeeded>,
        }

        impl Reads for Recording {
            fn channels(&self) -> Vec<ChannelDetails> {
                self.calls.borrow_mut().push("channels");
                Vec::new()
            }

            fn bump_claims_open(&self) -> bool {
                self.calls.borrow_mut().push("bump_claims_open");
                self.need.is_some()
            }

            fn close_bump_status(&self) -> Option<CloseFundingNeeded> {
                self.calls.borrow_mut().push("close_bump_status");
                self.need
            }

            fn settled(&self) -> BTreeSet<Txid> {
                self.calls.borrow_mut().push("settled");
                BTreeSet::new()
            }

            fn unspent(&self) -> Vec<UnspentOutput> {
                self.calls.borrow_mut().push("unspent");
                Vec::new()
            }

            fn held(&self) -> Vec<OutPoint> {
                self.calls.borrow_mut().push("held");
                Vec::new()
            }

            fn balances(&self) -> BalanceDetails {
                self.calls.borrow_mut().push("balances");
                balances(Vec::new())
            }

            fn tip(&self) -> u32 {
                self.calls.borrow_mut().push("tip");
                TIP
            }
        }

        let need = CloseFundingNeeded {
            min: Sat(546),
            recommended: Sat(1_200),
            unconfirmed: Sat(300),
        };
        let node = Recording {
            calls: RefCell::new(Vec::new()),
            need: Some(need),
        };
        let sample = settled_sample(&node);
        assert_eq!(
            *node.calls.borrow(),
            vec![
                "channels",
                "bump_claims_open",
                "close_bump_status",
                "settled",
                "unspent",
                "held",
                "balances",
                "tip",
                "channels",
            ]
        );
        let reported = super::report(
            &sample,
            Vec::new(),
            StuckSendAfter::default(),
            FeeRate::from_sat_per_kwu(500),
            &SpliceInRecords::default(),
            false,
            config(),
        );
        assert_eq!(reported.close_needs_coins, Some(need));
    }

    #[test]
    fn sweep_hold_reasons_map_one_to_one_with_strict_floor_vs_ceil_rounding() {
        use tender_ldk_engine::SweepFeePercent;

        for (est_kwu, max_kwu, exp_est, exp_lim) in [
            (254_u32, 253_u32, 2_u64, 1_u64),
            (1_250, 253, 5, 1),
            (6_251, 6_250, 26, 25),
            (500_000, 6_250, 2_000, 25),
        ] {
            let mapped = closing_hold(SweepHoldReason::FeeRateOverLimit {
                estimate_sat_per_1000_weight: est_kwu,
                max_sat_per_1000_weight: max_kwu,
            });
            assert_eq!(
                mapped,
                ClosingHold::FeeOverLimit {
                    estimate: SatPerVb::new(exp_est).unwrap(),
                    limit: MaxSweepFeeRate(SatPerVb::new(exp_lim).unwrap()),
                },
                "est={est_kwu}, max={max_kwu}"
            );
            assert!(exp_est > exp_lim);
        }

        assert_eq!(
            closing_hold(SweepHoldReason::FeeShareOverLimit {
                fee_sat: 3_019,
                max_percent: SweepFeePercent::new(30).unwrap(),
            }),
            ClosingHold::FeeOverShare {
                fee: Msat(3_019_000),
                max_share: MaxSweepFeeShare::new(30).unwrap(),
            }
        );

        assert_eq!(
            closing_hold(SweepHoldReason::Uneconomic { fee_sat: 111 }),
            ClosingHold::Uneconomic { fee: Msat(111_000) }
        );
    }

    #[test]
    fn held_unswept_output_surfaces_in_pending_without_uncounted() {
        use tender_ldk_engine::SweepFeePercent;

        for (reason, expected_hold) in [
            (
                SweepHoldReason::FeeRateOverLimit {
                    estimate_sat_per_1000_weight: 1_250,
                    max_sat_per_1000_weight: 253,
                },
                ClosingHold::FeeOverLimit {
                    estimate: SatPerVb::new(5).unwrap(),
                    limit: MaxSweepFeeRate(SatPerVb::new(1).unwrap()),
                },
            ),
            (
                SweepHoldReason::FeeShareOverLimit {
                    fee_sat: 3_019,
                    max_percent: SweepFeePercent::new(30).unwrap(),
                },
                ClosingHold::FeeOverShare {
                    fee: Msat(3_019_000),
                    max_share: MaxSweepFeeShare::default(),
                },
            ),
            (
                SweepHoldReason::Uneconomic { fee_sat: 111 },
                ClosingHold::Uneconomic { fee: Msat(111_000) },
            ),
        ] {
            let held_stage = Stage {
                sweep: Some(PendingSweepBalance::PendingBroadcast {
                    channel_id: Some(closed()),
                    amount_satoshis: OWED,
                    hold: Some(reason),
                }),
                ..released()
            };
            let reported = at_rest(held_stage);
            assert_eq!(
                reported.pending,
                vec![closing_part(Unlocks::Released {
                    held: Some(expected_hold),
                })]
            );
            assert_eq!(
                reported.balance,
                Balance::new([Msat(OTHER)], [Msat(OWED * 1_000)])
            );
            assert!(!reported.uncounted);
        }
    }

    #[test]
    fn two_held_outputs_on_one_channel_sum_amount_and_report_largest_single_output_fee() {
        use tender_ldk_engine::SweepFeePercent;

        let max_percent = SweepFeePercent::new(30).unwrap();
        let share_outputs = [
            PendingSweepBalance::PendingBroadcast {
                channel_id: Some(closed()),
                amount_satoshis: 10_000,
                hold: Some(SweepHoldReason::FeeShareOverLimit {
                    fee_sat: 3_500,
                    max_percent,
                }),
            },
            PendingSweepBalance::PendingBroadcast {
                channel_id: Some(closed()),
                amount_satoshis: 20_000,
                hold: Some(SweepHoldReason::FeeShareOverLimit {
                    fee_sat: 6_500,
                    max_percent,
                }),
            },
        ];
        for pair in [
            vec![share_outputs[0].clone(), share_outputs[1].clone()],
            vec![share_outputs[1].clone(), share_outputs[0].clone()],
        ] {
            let reported = report(
                &[],
                &BalanceDetails {
                    pending_balances_from_channel_closures: pair,
                    ..balances(Vec::new())
                },
                &[],
                FeeRate::from_sat_per_kwu(500),
                &SpliceInRecords::default(),
                config(),
            );
            assert_eq!(
                reported.pending,
                vec![PendingPart::Closing {
                    amount: Msat(30_000_000),
                    channel: closed(),
                    unlocks: Unlocks::Released {
                        held: Some(ClosingHold::FeeOverShare {
                            fee: Msat(6_500_000),
                            max_share: MaxSweepFeeShare::new(30).unwrap(),
                        }),
                    },
                }]
            );
            assert!(!reported.uncounted);
        }

        let uneconomic_outputs = [
            PendingSweepBalance::PendingBroadcast {
                channel_id: Some(closed()),
                amount_satoshis: 400,
                hold: Some(SweepHoldReason::Uneconomic { fee_sat: 500 }),
            },
            PendingSweepBalance::PendingBroadcast {
                channel_id: Some(closed()),
                amount_satoshis: 600,
                hold: Some(SweepHoldReason::Uneconomic { fee_sat: 900 }),
            },
        ];
        for pair in [
            vec![uneconomic_outputs[0].clone(), uneconomic_outputs[1].clone()],
            vec![uneconomic_outputs[1].clone(), uneconomic_outputs[0].clone()],
        ] {
            let reported = report(
                &[],
                &BalanceDetails {
                    pending_balances_from_channel_closures: pair,
                    ..balances(Vec::new())
                },
                &[],
                FeeRate::from_sat_per_kwu(500),
                &SpliceInRecords::default(),
                config(),
            );
            assert_eq!(
                reported.pending,
                vec![PendingPart::Closing {
                    amount: Msat(1_000_000),
                    channel: closed(),
                    unlocks: Unlocks::Released {
                        held: Some(ClosingHold::Uneconomic { fee: Msat(900_000) }),
                    },
                }]
            );
            assert!(!reported.uncounted);
        }
    }
}
