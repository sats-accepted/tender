//! Spec 00, One balance; spec 01, The API; spec 03, The balance: reads the node's channels,
//! balances, on-chain outputs, fee estimate, and `tender / splice_ins` records into the core's
//! `compute_balance`.

use std::time::Duration;

use ldk_node::bitcoin::Txid;
use ldk_node::lightning::ln::channel_state::SpliceCandidateStatus;
use ldk_node::lightning::ln::types::ChannelId;
use ldk_node::payment::{ConfirmationStatus, UnspentOutput};
use ldk_node::{
    BalanceDetails, ChannelDetails, InboundHTLCDetails, InboundHTLCStateDetails, LightningBalance,
    SpliceCandidate, SpliceParameters, UserSpliceId,
};
use tender_core::amount::{Msat, Sat};
use tender_core::balance::{
    Balance, BalanceSnapshot, LiveSpliceIn, PendingPart, SignedSplice, UnconfirmedCoin,
    compute_balance, synced_at,
};
use tender_core::error::ErrorKind;
use tender_core::fee_rate::{Bid, FeeRate};
use tokio::task::JoinError;

use crate::Wallet;
use crate::channels::closing;
use crate::kv::{KvError, SpliceInRecord, SpliceInRecordState, SpliceInRecords};
use crate::splice_in::{self, SpliceInConfig};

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
    pub pending: Vec<PendingPart<Txid>>,
    /// Whether funds exist that neither spendable nor pending includes (spec 03, The balance).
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

fn channel_id(balance: &LightningBalance) -> ChannelId {
    match balance {
        LightningBalance::ClaimableAwaitingConfirmations { channel_id, .. }
        | LightningBalance::ClaimableOnChannelClose { channel_id, .. }
        | LightningBalance::ContentiousClaimable { channel_id, .. }
        | LightningBalance::CounterpartyRevokedOutputClaimable { channel_id, .. }
        | LightningBalance::MaybePreimageClaimableHTLC { channel_id, .. }
        | LightningBalance::MaybeTimeoutClaimableHTLC { channel_id, .. } => *channel_id,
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

fn candidate_signed(
    candidate: &SpliceCandidate,
    confirmed: Option<(Txid, u32)>,
) -> Option<SignedSplice<Txid>> {
    match &candidate.status {
        SpliceCandidateStatus::Negotiated { txid, .. } => {
            let confirmations = confirmed
                .filter(|(confirmed_txid, _)| *confirmed_txid == *txid)
                .map_or(0, |(_, depth)| depth);
            Some(SignedSplice {
                txid: *txid,
                confirmations,
            })
        }
        _ => None,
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
            let chosen = confirmed
                .and_then(|(confirmed_txid, _)| {
                    group.entries.iter().copied().find(|(candidate, _)| {
                        matches!(
                            candidate.status,
                            SpliceCandidateStatus::Negotiated { txid, .. } if txid == confirmed_txid
                        )
                    })
                })
                .or_else(|| {
                    group.entries.iter().copied().rfind(|(candidate, _)| {
                        matches!(candidate.status, SpliceCandidateStatus::Negotiated { .. })
                    })
                })
                .or_else(|| group.entries.last().copied());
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
                                record.state,
                                SpliceInRecordState::Signed { txid: rec_txid } if rec_txid == txid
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

fn report(
    channels: &[ChannelDetails],
    balances: &BalanceDetails,
    unspent: &[UnspentOutput],
    funding_fee_rate: FeeRate,
    splice_records: &SpliceInRecords,
    config: SpliceInConfig,
) -> BalanceReport {
    let is_open = |id: ChannelId| {
        channels
            .iter()
            .any(|channel| !closing(channel) && channel.channel_id == id)
    };
    let has_closing = channels.iter().any(closing);
    let has_elsewhere = balances
        .lightning_balances
        .iter()
        .any(|balance| !is_open(channel_id(balance)));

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
    // Coins locked before `funding_contributed` creates a candidate, or awaiting `DiscardFunding`
    // release (ldk-node c99d02a src/event.rs:3196), are never dropped silently.
    let mut has_unaccounted_locked = false;
    if !has_live_splice_in_candidate {
        let locked_confirmed: Vec<Sat> = unspent
            .iter()
            .filter(|output| {
                output.is_locked
                    && matches!(
                        output.confirmation_status,
                        ConfirmationStatus::Confirmed { .. }
                    )
            })
            .map(|output| Sat(output.value_sats))
            .collect();
        if !locked_confirmed.is_empty() {
            let has_negotiating = splice_records
                .records
                .iter()
                .any(|record| matches!(record.state, SpliceInRecordState::Negotiating));
            if has_negotiating {
                let added = Sat(locked_confirmed
                    .iter()
                    .fold(0_u64, |acc, sat| acc.saturating_add(sat.0)));
                live_splice_ins.push(LiveSpliceIn {
                    added,
                    signed: None,
                });
            } else {
                has_unaccounted_locked = true;
            }
        }
        if unspent.iter().any(|output| {
            output.is_locked
                && matches!(output.confirmation_status, ConfirmationStatus::Unconfirmed)
        }) {
            has_unaccounted_locked = true;
        }
    }
    let (channel, _) = splice_in::channel_state(config.lsp, channels, &splice_records.records);
    let bid = Bid::resolve(None, funding_fee_rate, config.max_onchain_fee_rate);

    let computed = compute_balance(BalanceSnapshot {
        spendable,
        incoming_htlcs,
        unconfirmed,
        confirmed,
        live_splice_ins,
        channel,
        bid,
        max_splice_in_fee_share: config.max_splice_in_fee_share,
        has_closing_or_closed_funds: has_closing
            || has_elsewhere
            || !balances.pending_balances_from_channel_closures.is_empty(),
        has_missing_splice_in_record: missing_record,
        has_unaccounted_locked_coins: has_unaccounted_locked,
        has_undecodable_splice_in_record: splice_records.undecodable > 0,
    });
    BalanceReport {
        balance: computed.balance,
        pending: computed.pending,
        uncounted: computed.uncounted,
        synced: WalletSyncTimes::default(),
    }
}

struct NodeBalanceSnapshot {
    channels: Vec<ChannelDetails>,
    balances: BalanceDetails,
    unspent: Vec<UnspentOutput>,
    funding_fee_rate: FeeRate,
    synced: WalletSyncTimes,
}

impl Wallet {
    /// The balance as the node's chain view has it, which LDK Node's background sync keeps
    /// current, and when that view last synced.
    ///
    /// # Errors
    ///
    /// Reading `tender / splice_ins` fails, or the runtime shuts down.
    pub async fn balance(&self) -> Result<BalanceReport, BalanceError> {
        // Node before KV: a newly started splice's record is written before LDK creates its candidate.
        let snapshot = self
            .blocking(|node| {
                // Channels before unspent: a splice-in starting between the reads locks coins
                // before adding a candidate, so coins are never counted twice.
                let channels = node.list_channels();
                let balances = node.list_balances();
                let unspent = node.onchain_payment().list_unspent();
                let funding_fee_rate =
                    FeeRate::from_sat_per_kwu(node.funding_fee_rate().to_sat_per_kwu());
                let status = node.status();
                NodeBalanceSnapshot {
                    channels,
                    balances,
                    unspent,
                    funding_fee_rate,
                    synced: WalletSyncTimes {
                        lightning: status
                            .latest_lightning_wallet_sync_timestamp
                            .map(Duration::from_secs),
                        onchain: status
                            .latest_onchain_wallet_sync_timestamp
                            .map(Duration::from_secs),
                    },
                }
            })
            .await
            .map_err(BalanceError::Shutdown)?;
        let splice_records = self.kv.list_splice_ins().await?;
        let config = SpliceInConfig {
            lsp: self.lsp,
            max_onchain_fee_rate: self.max_onchain_fee_rate,
            max_splice_in_fee_share: self.max_splice_in_fee_share,
        };
        Ok(BalanceReport {
            synced: snapshot.synced,
            ..report(
                &snapshot.channels,
                &snapshot.balances,
                &snapshot.unspent,
                snapshot.funding_fee_rate,
                &splice_records,
                config,
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use ldk_node::bitcoin::hashes::Hash as _;
    use ldk_node::bitcoin::secp256k1::PublicKey;
    use ldk_node::bitcoin::{BlockHash, OutPoint};
    use ldk_node::config::ChannelConfig;
    use ldk_node::lightning::ln::channel_state::{ChannelShutdownState, ConfirmedSpliceCandidate};
    use ldk_node::lightning_types::features::{ChannelTypeFeatures, InitFeatures};
    use ldk_node::lightning_types::payment::PaymentHash;
    use ldk_node::{
        ChannelCounterparty, SpliceCandidate, SpliceContribution, SpliceDetails, UserChannelId,
        UserSpliceId,
    };
    use tender_core::fee_rate::MaxOnchainFeeRate;
    use tender_core::splice_in::MaxSpliceInFeeShare;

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
            max_onchain_fee_rate: MaxOnchainFeeRate::default(),
            max_splice_in_fee_share: MaxSpliceInFeeShare::default(),
        }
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

    #[test]
    fn an_outbound_htlc_is_not_pending() {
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
            pending_outbound_htlcs: vec![ldk_node::OutboundHTLCDetails {
                htlc_id: Some(1),
                amount_msat: 5_000,
                cltv_expiry: 200,
                payment_hash: PaymentHash([2; 32]),
                state: Some(ldk_node::OutboundHTLCStateDetails::Committed),
                skimmed_fee_msat: None,
                is_dust: false,
            }],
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
                pending: Vec::new(),
                uncounted: true,
                synced: WalletSyncTimes::default(),
            }
        );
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
                state: SpliceInRecordState::Signed { txid },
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
                state: SpliceInRecordState::Signed { txid: first_txid },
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
                state: SpliceInRecordState::Signed { txid: first_txid },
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
}
