//! Spec 01, The API: the wallet's channels, read from the node into the library's own type.

use ldk_node::ChannelDetails;
use ldk_node::bitcoin::OutPoint;
use ldk_node::bitcoin::secp256k1::PublicKey;
use ldk_node::lightning::ln::channel_state::ChannelShutdownState;
use ldk_node::lightning::ln::types::ChannelId;
use ldk_node::lightning_types::features::ChannelTypeFeatures;
use tender_core::amount::{Msat, Sat};
use tender_core::error::ErrorKind;
use tokio::task::JoinError;

use crate::Wallet;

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
}

#[cfg(test)]
mod tests {
    use ldk_node::bitcoin::Txid;
    use ldk_node::bitcoin::hashes::Hash;
    use ldk_node::config::ChannelConfig;
    use ldk_node::lightning_types::features::InitFeatures;
    use ldk_node::{ChannelCounterparty, UserChannelId};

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
}
