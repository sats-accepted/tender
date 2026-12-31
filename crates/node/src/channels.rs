//! Spec 01, The API: channel reads, cooperative closes, and emergency force-closes.

use std::time::Duration;

use tender_core::amount::{Msat, Sat};
use tender_core::balance::SignedSplice;
use tender_core::error::ErrorKind;
use tender_core::receive::UnlockedSplice;
use tender_ldk_engine::bitcoin::secp256k1::PublicKey;
use tender_ldk_engine::bitcoin::{OutPoint, Txid};
use tender_ldk_engine::lightning::ln::channel_state::ChannelShutdownState;
use tender_ldk_engine::lightning::ln::types::ChannelId;
use tender_ldk_engine::lightning_types::features::ChannelTypeFeatures;
use tender_ldk_engine::{ChannelDetails, CloseChannelError, FailStop};
use tokio::runtime::Handle;
use tokio::task::JoinError;

use crate::Wallet;
use crate::receive::SLOT_WAIT;
use crate::slot::{SpliceSlot, Starting};
use crate::splice_in::{candidate_signed, reported_round};

#[derive(Debug, thiserror::Error)]
pub enum ChannelsError {
    #[error("listing the channels: the runtime shut down")]
    Shutdown(#[source] JoinError),
}

impl ChannelsError {
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::Shutdown(_) => ErrorKind::Transient,
        }
    }
}

/// A channel of the wallet's, as it lists them.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Channel {
    pub id: ChannelId,
    /// The peer at its other end.
    pub counterparty: PublicKey,
    pub state: ChannelState,
    /// The channel's value as its funding output holds it: until a splice locks, the funding
    /// before it.
    pub capacity: Msat,
    pub spendable: Msat,
    pub receivable: Msat,
    /// Once the funding transaction is negotiated: after a splice locks, the splice's.
    pub funding: Option<Funding>,
    /// Whether its current funding, the splice's once one locks, locks unconfirmed, once LDK
    /// knows the depth it needs.
    pub zero_conf: Option<bool>,
    /// Once LDK knows the channel's type.
    pub commitments: Option<Commitments>,
}

/// The transaction output that funds a channel, and how deep it is in the chain.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Funding {
    pub outpoint: OutPoint,
    /// Where LDK Node reports it.
    pub confirmations: Option<u32>,
}

/// Where a channel is in its life. LDK lists no channel once its close is signed or forced.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChannelState {
    /// A cooperative close begun and not yet signed.
    Closing,
    /// Ready, but not live: its peer is not connected, or the channel not yet reestablished.
    Offline,
    /// Not ready to carry payments: still opening, or waiting on a write of LDK's.
    Opening,
    Usable,
}

impl From<&ChannelDetails> for ChannelState {
    fn from(channel: &ChannelDetails) -> Self {
        if closing(channel) {
            Self::Closing
        } else if !channel.is_channel_ready {
            Self::Opening
        } else if !channel.is_usable {
            Self::Offline
        } else {
            Self::Usable
        }
    }
}

/// How a channel's commitment transactions pay their fee.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Commitments {
    /// Anchor outputs, with the commitment paying a fee of its own: either anchor type.
    Anchors,
    /// Neither kind of anchor channel.
    Other,
    /// No fee on the commitment; a child spends its anchor to pay it.
    ZeroFee,
}

impl From<&ChannelTypeFeatures> for Commitments {
    fn from(features: &ChannelTypeFeatures) -> Self {
        if features.supports_anchor_zero_fee_commitments() {
            Self::ZeroFee
        } else if features.supports_anchors_zero_fee_htlc_tx()
            || features.supports_anchors_nonzero_fee_htlc_tx()
        {
            Self::Anchors
        } else {
            Self::Other
        }
    }
}

/// Whether either end has begun to close `channel`.
pub(crate) fn closing(channel: &ChannelDetails) -> bool {
    channel
        .channel_shutdown_state
        .is_some_and(|state| state != ChannelShutdownState::NotShuttingDown)
}

/// The most one payment can carry over `channels`, routing fees included; `None` if none is
/// usable. The sum of their limits, as LDK can split a payment over them.
pub(crate) fn payment_limit(channels: &[ChannelDetails]) -> Option<Msat> {
    channels
        .iter()
        .filter(|channel| channel.is_usable)
        .map(|channel| channel.next_outbound_htlc_limit_msat)
        .reduce(u64::saturating_add)
        .map(Msat)
}

impl From<&ChannelDetails> for Channel {
    fn from(channel: &ChannelDetails) -> Self {
        Self {
            id: channel.channel_id,
            counterparty: channel.counterparty.node_id,
            state: channel.into(),
            capacity: Sat(channel.channel_value_sats).into(),
            spendable: Msat(channel.outbound_capacity_msat),
            receivable: Msat(channel.inbound_capacity_msat),
            funding: channel.funding_txo.map(|outpoint| Funding {
                outpoint,
                confirmations: channel.confirmations,
            }),
            zero_conf: channel.confirmations_required.map(|depth| depth == 0),
            commitments: channel.channel_type.as_ref().map(Commitments::from),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CloseMode {
    Cooperative,
    Force,
}

/// A close request accepted by the node. A requested cooperative close can still end as a
/// force-close if the peer stalls `closing_signed`; observe `WalletEvent::ChannelClosed` for
/// the actual `ClosingType`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CloseAccepted {
    pub channel_id: ChannelId,
    pub counterparty: PublicKey,
    pub requested_mode: CloseMode,
}

#[derive(Debug, thiserror::Error)]
pub enum CloseError {
    #[error("channel {channel_id} is already closing")]
    AlreadyClosing { channel_id: ChannelId },
    #[error("channel {channel_id} is not open")]
    ChannelNotFound { channel_id: ChannelId },
    #[error("the node has fail-stopped")]
    FailStopped(#[source] Box<FailStop>),
    #[error("closing channel {channel_id} failed")]
    Failed {
        channel_id: ChannelId,
        #[source]
        source: CloseChannelError,
    },
    #[error("channel {channel_id} is waiting on a monitor update; try again shortly")]
    MonitorUpdatePending { channel_id: ChannelId },
    #[error("wallet has {count} channels; name the channel to close")]
    MultipleChannels { count: usize },
    #[error("the wallet has no open channel to close")]
    NoChannel,
    #[error("peer {counterparty} is offline; reconnect to close cooperatively or force-close")]
    PeerDisconnected {
        channel_id: ChannelId,
        counterparty: PublicKey,
    },
    #[error("channel {channel_id} has pending HTLC events; try again shortly")]
    PendingHtlcEvents { channel_id: ChannelId },
    #[error("closing the channel: the runtime shut down")]
    Shutdown(#[source] JoinError),
    #[error("channel {channel_id} has a splice negotiation in progress; try again shortly")]
    SpliceInProgress { channel_id: ChannelId },
    #[error("another splice or buy held the splice slot for {waited:?}; try again shortly")]
    SpliceStarting { waited: Duration },
    #[error(
        "channel {channel_id} has an unlocked splice ({splice}); wait for it to confirm before closing cooperatively"
    )]
    SpliceUnlocked {
        channel_id: ChannelId,
        splice: UnlockedSplice<Txid>,
    },
    #[error("refusing force-close: store freshness is not proven")]
    StoreFreshnessUnproven,
}

impl CloseError {
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::AlreadyClosing { .. }
            | Self::ChannelNotFound { .. }
            | Self::MultipleChannels { .. }
            | Self::NoChannel
            | Self::SpliceInProgress { .. }
            | Self::SpliceUnlocked { .. }
            | Self::StoreFreshnessUnproven => ErrorKind::State,
            Self::FailStopped(_)
            | Self::MonitorUpdatePending { .. }
            | Self::PeerDisconnected { .. }
            | Self::PendingHtlcEvents { .. }
            | Self::Shutdown(_)
            | Self::SpliceStarting { .. } => ErrorKind::Transient,
            Self::Failed { .. } => ErrorKind::Internal,
        }
    }
}

fn select_channel(
    channels: &[ChannelDetails],
    channel_id: Option<ChannelId>,
) -> Result<&ChannelDetails, CloseError> {
    match channel_id {
        None => match channels {
            [] => Err(CloseError::NoChannel),
            [only] => Ok(only),
            many => Err(CloseError::MultipleChannels { count: many.len() }),
        },
        Some(channel_id) => channels
            .iter()
            .find(|channel| channel.channel_id == channel_id)
            .ok_or(CloseError::ChannelNotFound { channel_id }),
    }
}

/// Returns any unlocked splice on `channel`, including LSP-initiated rounds.
fn any_unlocked_splice(channel: &ChannelDetails) -> Option<UnlockedSplice<Txid>> {
    let details = channel.splice_details.as_ref()?;
    let confirmed = details
        .confirmed_candidate
        .as_ref()
        .map(|candidate| (candidate.txid, candidate.confirmations));
    let candidates: Vec<_> = details.candidates.iter().collect();
    if let Some(round) = reported_round(&candidates, confirmed, |candidate| candidate) {
        return Some(
            candidate_signed(round, confirmed)
                .map_or(UnlockedSplice::Negotiating, UnlockedSplice::Signed),
        );
    }
    Some(
        confirmed.map_or(UnlockedSplice::Negotiating, |(txid, confirmations)| {
            UnlockedSplice::Signed(SignedSplice {
                txid,
                confirmations,
            })
        }),
    )
}

fn prepare_cooperative_close(
    channels: &[ChannelDetails],
    channel_id: Option<ChannelId>,
) -> Result<(ChannelId, PublicKey), CloseError> {
    let target = select_channel(channels, channel_id)?;
    // Check already-closing before splice state and LDK so rerunning resumes offline closes.
    if closing(target) {
        return Err(CloseError::AlreadyClosing {
            channel_id: target.channel_id,
        });
    }
    if let Some(splice) = any_unlocked_splice(target) {
        return Err(CloseError::SpliceUnlocked {
            channel_id: target.channel_id,
            splice,
        });
    }
    Ok((target.channel_id, target.counterparty.node_id))
}

fn map_close_channel_error(
    channel_id: ChannelId,
    counterparty: PublicKey,
    error: CloseChannelError,
    fail_stop: Option<FailStop>,
) -> CloseError {
    match error {
        CloseChannelError::AlreadyClosing => CloseError::AlreadyClosing { channel_id },
        CloseChannelError::ChannelNotFound => CloseError::ChannelNotFound { channel_id },
        CloseChannelError::FailStopped | CloseChannelError::NotRunning => match fail_stop {
            Some(stop) => CloseError::FailStopped(Box::new(stop)),
            None => CloseError::Failed {
                channel_id,
                source: error,
            },
        },
        CloseChannelError::MonitorUpdatePending => CloseError::MonitorUpdatePending { channel_id },
        CloseChannelError::Other(_) => CloseError::Failed {
            channel_id,
            source: error,
        },
        CloseChannelError::PeerDisconnected => CloseError::PeerDisconnected {
            channel_id,
            counterparty,
        },
        CloseChannelError::PendingHtlcEvents => CloseError::PendingHtlcEvents { channel_id },
        CloseChannelError::Quiescent => CloseError::SpliceInProgress { channel_id },
    }
}

async fn acquire_close_slot(
    runtime: &Handle,
    slot: &SpliceSlot,
    wait: Duration,
) -> Result<Starting, CloseError> {
    let waiting = {
        let _entered = runtime.enter();
        tokio::time::timeout(wait, slot.start())
    };
    waiting
        .await
        .map_err(|_| CloseError::SpliceStarting { waited: wait })
}

async fn run_with_close_slot<T: Send + 'static>(
    runtime: &Handle,
    slot: &SpliceSlot,
    wait: Duration,
    call: impl FnOnce() -> T + Send + 'static,
) -> Result<T, CloseError> {
    let guard = acquire_close_slot(runtime, slot, wait).await?;
    // Move the slot guard into the blocking task so dropping the caller cannot release it early.
    crate::joined(runtime.spawn_blocking(move || {
        let _slot = guard;
        call()
    }))
    .await
    .map_err(CloseError::Shutdown)
}

impl Wallet {
    /// The node's channels, the one with the LSP among them.
    ///
    /// # Errors
    ///
    /// The runtime shuts down.
    pub async fn list_channels(&self) -> Result<Vec<Channel>, ChannelsError> {
        self.blocking(|node| node.list_channels().iter().map(Channel::from).collect())
            .await
            .map_err(ChannelsError::Shutdown)
    }

    /// Starts a cooperative close of `channel_id` (or the wallet's sole open channel when `None`).
    ///
    /// Allowed on unproven host stores as well as local SQLite; a cooperative close can still
    /// escalate to a force-close if the peer stalls `closing_signed`, so observe
    /// [`crate::WalletEvent::ChannelClosed`] for the actual [`crate::ClosingType`].
    ///
    /// # Errors
    ///
    /// The node fail-stopped, another splice or liquidity buy held the splice slot past
    /// `SLOT_WAIT`, no matching unique channel exists, the channel is already closing or has an
    /// unlocked splice, LDK refused to start the close, or the runtime shut down.
    pub async fn close_channel(
        &self,
        channel_id: Option<ChannelId>,
    ) -> Result<CloseAccepted, CloseError> {
        if let Some(stop) = self.node.fail_stop() {
            return Err(CloseError::FailStopped(Box::new(stop)));
        }
        let node = std::sync::Arc::clone(&self.node);
        run_with_close_slot(&self.runtime, &self.splice_slot, SLOT_WAIT, move || {
            if let Some(stop) = node.fail_stop() {
                return Err(CloseError::FailStopped(Box::new(stop)));
            }
            let channels = node.list_channels();
            let (target_id, counterparty) = prepare_cooperative_close(&channels, channel_id)?;
            node.close_channel_detailed(&target_id, counterparty)
                .map_err(|err| {
                    map_close_channel_error(target_id, counterparty, err, node.fail_stop())
                })?;
            Ok(CloseAccepted {
                channel_id: target_id,
                counterparty,
                requested_mode: CloseMode::Cooperative,
            })
        })
        .await?
    }

    /// Unilaterally force-closes `channel_id` (or the wallet's sole open channel when `None`).
    ///
    /// Refused on host-supplied stores whose freshness is not proven. Local SQLite is trusted
    /// rather than cryptographically proven, so force-closing from a restored stale local backup
    /// can broadcast a revoked commitment and lose the entire channel balance. Bypasses the splice
    /// slot so an emergency exit never waits behind a stalled negotiation.
    ///
    /// # Errors
    ///
    /// Store freshness is unproven, the node fail-stopped, no matching unique channel exists,
    /// LDK refused to force-close, or the runtime shut down.
    pub async fn force_close_channel(
        &self,
        channel_id: Option<ChannelId>,
    ) -> Result<CloseAccepted, CloseError> {
        if !self.store_freshness.allows_force_close() {
            return Err(CloseError::StoreFreshnessUnproven);
        }
        if let Some(stop) = self.node.fail_stop() {
            return Err(CloseError::FailStopped(Box::new(stop)));
        }
        self.blocking(move |node| {
            if let Some(stop) = node.fail_stop() {
                return Err(CloseError::FailStopped(Box::new(stop)));
            }
            let channels = node.list_channels();
            let target = select_channel(&channels, channel_id)?;
            let (target_id, counterparty) = (target.channel_id, target.counterparty.node_id);
            node.force_close_channel_detailed(
                &target_id,
                counterparty,
                Some("User requested force-close".to_owned()),
            )
            .map_err(|err| {
                map_close_channel_error(target_id, counterparty, err, node.fail_stop())
            })?;
            Ok(CloseAccepted {
                channel_id: target_id,
                counterparty,
                requested_mode: CloseMode::Force,
            })
        })
        .await
        .map_err(CloseError::Shutdown)?
    }
}

#[cfg(test)]
mod tests {
    use tender_ldk_engine::bitcoin::hashes::Hash;
    use tender_ldk_engine::bitcoin::{OutPoint, Txid};
    use tender_ldk_engine::config::ChannelConfig;
    use tender_ldk_engine::lightning_types::features::InitFeatures;
    use tender_ldk_engine::{ChannelCounterparty, UserChannelId};

    use super::*;

    const LSP: &str = "02eec7245d6b7d2ccb30380bfbe2a3648cd7a942653f5aa340edcea1f283686619";

    /// A usable zero-conf, zero-fee channel of 74,800 sat, its funding unconfirmed.
    fn listed() -> ChannelDetails {
        ChannelDetails {
            channel_id: ChannelId([1; 32]),
            counterparty: ChannelCounterparty {
                node_id: LSP.parse().unwrap(),
                features: InitFeatures::empty(),
                unspendable_punishment_reserve: 0,
                forwarding_info: None,
                outbound_htlc_minimum_msat: None,
                outbound_htlc_maximum_msat: None,
            },
            funding_txo: Some(OutPoint::new(Txid::from_byte_array([2; 32]), 1)),
            funding_redeem_script: None,
            short_channel_id: None,
            outbound_scid_alias: None,
            inbound_scid_alias: None,
            channel_value_sats: 74_800,
            unspendable_punishment_reserve: None,
            user_channel_id: UserChannelId(0),
            feerate_sat_per_1000_weight: 0,
            outbound_capacity_msat: 68_000_000,
            inbound_capacity_msat: 5_800_000,
            confirmations_required: Some(0),
            confirmations: Some(0),
            is_outbound: false,
            is_channel_ready: true,
            is_usable: true,
            is_announced: false,
            cltv_expiry_delta: None,
            next_outbound_htlc_limit_msat: 0,
            next_outbound_htlc_minimum_msat: 0,
            next_splice_out_maximum_sat: 0,
            force_close_spend_delay: None,
            inbound_htlc_minimum_msat: 0,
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

    #[test]
    fn a_payments_limit_sums_the_usable_channels_and_is_none_without_one() {
        let channel = |is_usable, next_outbound_htlc_limit_msat| ChannelDetails {
            is_usable,
            next_outbound_htlc_limit_msat,
            ..listed()
        };
        assert_eq!(payment_limit(&[]), None);
        assert_eq!(payment_limit(&[channel(false, 5)]), None);
        assert_eq!(payment_limit(&[channel(true, 0)]), Some(Msat(0)));
        assert_eq!(
            payment_limit(&[channel(true, 5), channel(false, 7), channel(true, 11)]),
            Some(Msat(16))
        );
    }

    #[test]
    fn a_listed_channel_reads_into_the_librarys_own() {
        assert_eq!(
            Channel::from(&listed()),
            Channel {
                id: ChannelId([1; 32]),
                counterparty: LSP.parse().unwrap(),
                state: ChannelState::Usable,
                capacity: Msat(74_800_000),
                spendable: Msat(68_000_000),
                receivable: Msat(5_800_000),
                funding: Some(Funding {
                    outpoint: OutPoint::new(Txid::from_byte_array([2; 32]), 1),
                    confirmations: Some(0),
                }),
                zero_conf: Some(true),
                commitments: Some(Commitments::ZeroFee),
            }
        );
    }

    #[test]
    fn what_ldk_does_not_know_yet_reads_as_unknown() {
        let channel = Channel::from(&ChannelDetails {
            funding_txo: None,
            confirmations_required: None,
            channel_type: None,
            ..listed()
        });
        assert_eq!(
            (channel.funding, channel.zero_conf, channel.commitments),
            (None, None, None)
        );
    }

    #[test]
    fn a_channel_needing_confirmations_is_not_zero_conf() {
        let channel = Channel::from(&ChannelDetails {
            confirmations_required: Some(3),
            ..listed()
        });
        assert_eq!(channel.zero_conf, Some(false));
    }

    #[test]
    fn a_closing_channel_is_closing_however_ready_it_was() {
        let closing = |ready| {
            ChannelState::from(&ChannelDetails {
                channel_shutdown_state: Some(ChannelShutdownState::NegotiatingClosingFee),
                is_channel_ready: ready,
                is_usable: ready,
                ..listed()
            })
        };
        assert_eq!(closing(true), ChannelState::Closing);
        assert_eq!(closing(false), ChannelState::Closing);
    }

    #[test]
    fn a_channel_not_yet_ready_is_opening() {
        let opening = ChannelDetails {
            is_channel_ready: false,
            is_usable: false,
            ..listed()
        };
        assert_eq!(ChannelState::from(&opening), ChannelState::Opening);
    }

    #[test]
    fn a_ready_channel_is_usable_only_while_its_peer_is_connected() {
        let offline = ChannelDetails {
            is_usable: false,
            ..listed()
        };
        assert_eq!(ChannelState::from(&offline), ChannelState::Offline);
        assert_eq!(ChannelState::from(&listed()), ChannelState::Usable);
    }

    #[test]
    fn zero_fee_commitments_are_told_from_anchors_and_the_rest() {
        let commitments = |features: ChannelTypeFeatures| Commitments::from(&features);
        assert_eq!(
            commitments(ChannelTypeFeatures::anchors_zero_fee_commitments()),
            Commitments::ZeroFee
        );
        assert_eq!(
            commitments(ChannelTypeFeatures::anchors_zero_htlc_fee_and_dependencies()),
            Commitments::Anchors
        );
        let mut nonzero_fee_htlcs = ChannelTypeFeatures::only_static_remote_key();
        nonzero_fee_htlcs.set_anchors_nonzero_fee_htlc_tx_required();
        assert_eq!(commitments(nonzero_fee_htlcs), Commitments::Anchors);
        assert_eq!(
            commitments(ChannelTypeFeatures::only_static_remote_key()),
            Commitments::Other
        );
    }

    #[test]
    fn each_channels_error_reports_its_kind() {
        assert_eq!(
            ChannelsError::Shutdown(crate::cancelled()).kind(),
            ErrorKind::Transient
        );
    }

    fn channel_with_id(id_byte: u8) -> ChannelDetails {
        ChannelDetails {
            channel_id: ChannelId([id_byte; 32]),
            ..listed()
        }
    }

    fn lsp_splice_candidate(
        status: tender_ldk_engine::lightning::ln::channel_state::SpliceCandidateStatus,
    ) -> tender_ldk_engine::SpliceCandidate {
        tender_ldk_engine::SpliceCandidate {
            contribution: None,
            status,
        }
    }

    #[test]
    fn select_channel_resolves_single_channel_or_returns_typed_error() {
        let one = channel_with_id(1);
        let two = channel_with_id(2);
        assert!(matches!(
            select_channel(&[], None),
            Err(CloseError::NoChannel)
        ));
        assert_eq!(
            select_channel(std::slice::from_ref(&one), None)
                .unwrap()
                .channel_id,
            one.channel_id
        );
        assert!(matches!(
            select_channel(&[one.clone(), two.clone()], None),
            Err(CloseError::MultipleChannels { count: 2 })
        ));
        assert_eq!(
            select_channel(&[one, two], Some(ChannelId([2; 32])))
                .unwrap()
                .channel_id,
            ChannelId([2; 32])
        );
        assert!(matches!(
            select_channel(&[], Some(ChannelId([9; 32]))),
            Err(CloseError::ChannelNotFound {
                channel_id
            }) if channel_id == ChannelId([9; 32])
        ));
    }

    #[test]
    fn prepare_cooperative_close_checks_already_closing_before_splice_state() {
        use tender_ldk_engine::SpliceDetails;
        use tender_ldk_engine::lightning::ln::channel_state::SpliceCandidateStatus;

        let channel = ChannelDetails {
            channel_shutdown_state: Some(ChannelShutdownState::NegotiatingClosingFee),
            splice_details: Some(SpliceDetails {
                candidates: vec![lsp_splice_candidate(
                    SpliceCandidateStatus::WaitingOnQuiescence,
                )],
                confirmed_candidate: None,
                received_splice_locked_txid: None,
            }),
            ..listed()
        };
        assert!(matches!(
            prepare_cooperative_close(&[channel], None),
            Err(CloseError::AlreadyClosing { channel_id }) if channel_id == ChannelId([1; 32])
        ));
    }

    #[test]
    fn prepare_cooperative_close_refuses_own_unlocked_splices() {
        use tender_ldk_engine::lightning::ln::channel_state::{
            ConfirmedSpliceCandidate, SpliceCandidateStatus,
        };
        use tender_ldk_engine::{
            SpliceCandidate, SpliceContribution, SpliceDetails, SpliceParameters,
        };

        let txid = Txid::from_byte_array([0xab; 32]);
        let own_splice = |status, confirmed_candidate| ChannelDetails {
            splice_details: Some(SpliceDetails {
                candidates: vec![SpliceCandidate {
                    contribution: Some(SpliceContribution {
                        parameters: SpliceParameters::In {
                            amount_sats: 10_000,
                        },
                        estimated_fee_sats: 300,
                        feerate_sat_per_kwu: 500,
                        user_splice_id: None,
                    }),
                    status,
                }],
                confirmed_candidate,
                received_splice_locked_txid: None,
            }),
            ..listed()
        };
        assert!(matches!(
            prepare_cooperative_close(
                &[own_splice(SpliceCandidateStatus::WaitingOnQuiescence, None)],
                None,
            ),
            Err(CloseError::SpliceUnlocked {
                splice: UnlockedSplice::Negotiating,
                ..
            })
        ));
        let signed_status = SpliceCandidateStatus::Negotiated {
            txid,
            new_channel_value_satoshis: 84_800,
        };
        assert!(matches!(
            prepare_cooperative_close(&[own_splice(signed_status.clone(), None)], None),
            Err(CloseError::SpliceUnlocked {
                splice: UnlockedSplice::Signed(SignedSplice {
                    txid: got,
                    confirmations: 0,
                }),
                ..
            }) if got == txid
        ));
        assert!(matches!(
            prepare_cooperative_close(
                &[own_splice(
                    signed_status,
                    Some(ConfirmedSpliceCandidate {
                        txid,
                        confirmations: 1,
                        confirmations_required: 1,
                        splice_locked_sent: false,
                    }),
                )],
                None,
            ),
            Err(CloseError::SpliceUnlocked {
                splice: UnlockedSplice::Signed(SignedSplice {
                    txid: got,
                    confirmations: 1,
                }),
                ..
            }) if got == txid
        ));
    }

    #[test]
    fn prepare_cooperative_close_refuses_lsp_and_empty_unlocked_splices() {
        use tender_ldk_engine::SpliceDetails;
        use tender_ldk_engine::lightning::ln::channel_state::{
            ConfirmedSpliceCandidate, SpliceCandidateStatus,
        };

        let txid = Txid::from_byte_array([0xab; 32]);
        let with_splice = |candidates, confirmed_candidate| ChannelDetails {
            splice_details: Some(SpliceDetails {
                candidates,
                confirmed_candidate,
                received_splice_locked_txid: None,
            }),
            ..listed()
        };
        assert!(matches!(
            prepare_cooperative_close(
                &[with_splice(
                    vec![lsp_splice_candidate(
                        SpliceCandidateStatus::WaitingOnQuiescence,
                    )],
                    None,
                )],
                None,
            ),
            Err(CloseError::SpliceUnlocked {
                splice: UnlockedSplice::Negotiating,
                ..
            })
        ));
        assert!(matches!(
            prepare_cooperative_close(
                &[with_splice(
                    vec![lsp_splice_candidate(SpliceCandidateStatus::Negotiated {
                        txid,
                        new_channel_value_satoshis: 90_000,
                    })],
                    None,
                )],
                None,
            ),
            Err(CloseError::SpliceUnlocked {
                splice: UnlockedSplice::Signed(SignedSplice {
                    txid: got,
                    confirmations: 0,
                }),
                ..
            }) if got == txid
        ));
        assert!(matches!(
            prepare_cooperative_close(&[with_splice(Vec::new(), None)], None),
            Err(CloseError::SpliceUnlocked {
                splice: UnlockedSplice::Negotiating,
                ..
            })
        ));
        assert!(matches!(
            prepare_cooperative_close(
                &[with_splice(
                    Vec::new(),
                    Some(ConfirmedSpliceCandidate {
                        txid,
                        confirmations: 2,
                        confirmations_required: 1,
                        splice_locked_sent: false,
                    }),
                )],
                None,
            ),
            Err(CloseError::SpliceUnlocked {
                splice: UnlockedSplice::Signed(SignedSplice {
                    txid: got,
                    confirmations: 2,
                }),
                ..
            }) if got == txid
        ));
    }

    #[test]
    fn acquire_close_slot_times_out_when_busy_and_succeeds_when_released() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_time()
            .build()
            .unwrap();
        let slot = SpliceSlot::default();
        let wait = Duration::from_millis(20);
        runtime.block_on(async {
            let buying = slot.buy().await;
            let err = acquire_close_slot(runtime.handle(), &slot, wait)
                .await
                .unwrap_err();
            assert!(matches!(err, CloseError::SpliceStarting { waited } if waited == wait));
            drop(buying);

            let starting = slot.start().await;
            let err = acquire_close_slot(runtime.handle(), &slot, wait)
                .await
                .unwrap_err();
            assert!(matches!(err, CloseError::SpliceStarting { waited } if waited == wait));
            drop(starting);

            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let (entered_tx, entered_rx) = std::sync::mpsc::channel();
            let handle = runtime.handle().clone();
            let slot_for_caller = slot.clone();
            let caller = tokio::spawn(async move {
                run_with_close_slot(&handle, &slot_for_caller, wait, move || {
                    entered_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                })
                .await
            });
            entered_rx.recv().unwrap();
            caller.abort();
            assert!(caller.await.unwrap_err().is_cancelled());
            assert!(matches!(
                acquire_close_slot(runtime.handle(), &slot, wait).await,
                Err(CloseError::SpliceStarting { .. })
            ));
            release_tx.send(()).unwrap();
            acquire_close_slot(runtime.handle(), &slot, Duration::from_secs(1))
                .await
                .unwrap();
        });
    }

    fn test_fail_stop() -> FailStop {
        FailStop {
            operation: tender_ldk_engine::FailStopOperation::ReserveWrite,
            record: tender_ldk_engine::FailStopRecord::Payment(
                tender_ldk_engine::lightning::ln::channelmanager::PaymentId([9; 32]),
            ),
            cause: tender_ldk_engine::FailStopCause::Cancelled,
        }
    }

    #[test]
    fn map_close_channel_error_preserves_every_variant_and_context() {
        let id = ChannelId([5; 32]);
        let peer: PublicKey = LSP.parse().unwrap();
        let map = |err, fail_stop| map_close_channel_error(id, peer, err, fail_stop);

        assert!(matches!(
            map(CloseChannelError::AlreadyClosing, None),
            CloseError::AlreadyClosing { channel_id } if channel_id == id
        ));
        assert!(matches!(
            map(CloseChannelError::ChannelNotFound, None),
            CloseError::ChannelNotFound { channel_id } if channel_id == id
        ));
        assert!(matches!(
            map(CloseChannelError::FailStopped, Some(test_fail_stop())),
            CloseError::FailStopped(stop) if *stop == test_fail_stop()
        ));
        assert!(matches!(
            map(CloseChannelError::MonitorUpdatePending, None),
            CloseError::MonitorUpdatePending { channel_id } if channel_id == id
        ));
        assert!(matches!(
            map(CloseChannelError::NotRunning, Some(test_fail_stop())),
            CloseError::FailStopped(stop) if *stop == test_fail_stop()
        ));
        assert!(matches!(
            map(CloseChannelError::NotRunning, None),
            CloseError::Failed {
                channel_id,
                source: CloseChannelError::NotRunning,
            } if channel_id == id
        ));
        assert!(matches!(
            map(CloseChannelError::Other("shutdown script failed".to_owned()), None),
            CloseError::Failed {
                channel_id,
                source: CloseChannelError::Other(msg),
            } if channel_id == id && msg == "shutdown script failed"
        ));
        assert!(matches!(
            map(CloseChannelError::PeerDisconnected, None),
            CloseError::PeerDisconnected {
                channel_id,
                counterparty,
            } if channel_id == id && counterparty == peer
        ));
        assert!(matches!(
            map(CloseChannelError::PendingHtlcEvents, None),
            CloseError::PendingHtlcEvents { channel_id } if channel_id == id
        ));
        assert!(matches!(
            map(CloseChannelError::Quiescent, None),
            CloseError::SpliceInProgress { channel_id } if channel_id == id
        ));
    }

    #[test]
    fn each_close_error_reports_its_kind() {
        let id = ChannelId([1; 32]);
        let peer: PublicKey = LSP.parse().unwrap();
        let state = [
            CloseError::AlreadyClosing { channel_id: id },
            CloseError::ChannelNotFound { channel_id: id },
            CloseError::MultipleChannels { count: 2 },
            CloseError::NoChannel,
            CloseError::SpliceInProgress { channel_id: id },
            CloseError::SpliceUnlocked {
                channel_id: id,
                splice: UnlockedSplice::Negotiating,
            },
            CloseError::StoreFreshnessUnproven,
        ];
        for err in state {
            assert_eq!(err.kind(), ErrorKind::State, "{err}");
        }
        let transient = [
            CloseError::FailStopped(Box::new(test_fail_stop())),
            CloseError::MonitorUpdatePending { channel_id: id },
            CloseError::PeerDisconnected {
                channel_id: id,
                counterparty: peer,
            },
            CloseError::PendingHtlcEvents { channel_id: id },
            CloseError::Shutdown(crate::cancelled()),
            CloseError::SpliceStarting {
                waited: Duration::from_secs(10),
            },
        ];
        for err in transient {
            assert_eq!(err.kind(), ErrorKind::Transient, "{err}");
        }
        assert_eq!(
            CloseError::Failed {
                channel_id: id,
                source: CloseChannelError::Other("boom".to_owned()),
            }
            .kind(),
            ErrorKind::Internal
        );
    }
}
