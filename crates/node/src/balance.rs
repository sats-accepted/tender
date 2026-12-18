//! Spec 00, One balance: the open channels' funds, read into the core's balance. Spec 01, The
//! API: when the chain view behind it last synced.

use std::time::Duration;

use ldk_node::lightning::ln::types::ChannelId;
use ldk_node::{BalanceDetails, ChannelDetails, LightningBalance};
use tender_core::amount::{Msat, Sat};
use tender_core::balance::{Balance, synced_at};
use tender_core::error::ErrorKind;
use tokio::task::JoinError;

use crate::Wallet;
use crate::channels::closing;

#[derive(Debug, thiserror::Error)]
pub enum BalanceError {
    #[error("reading the balance: the runtime shut down")]
    Shutdown(#[source] JoinError),
}

impl BalanceError {
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::Shutdown(_) => ErrorKind::Transient,
        }
    }
}

/// The balance, and whether funds exist that it leaves out.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BalanceReport {
    pub balance: Balance,
    /// Funds of a closing or closed channel, or on chain, which the balance does not count
    /// until splicing can bring them back into the channel.
    pub uncounted: bool,
    /// When the chain view behind the balance last synced, since the Unix epoch, by the core's
    /// `synced_at`.
    pub synced_at: Option<Duration>,
}

/// What the balance needs of a listed channel.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Listed {
    id: ChannelId,
    outbound: Msat,
    closing: bool,
}

impl From<&ChannelDetails> for Listed {
    fn from(channel: &ChannelDetails) -> Self {
        Self {
            id: channel.channel_id,
            outbound: Msat(channel.outbound_capacity_msat),
            closing: closing(channel),
        }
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

/// What of an open channel's claimable balance is inbound HTLCs still waiting for their
/// preimage: their whole satoshis, and the sub-satoshi parts and dust LDK rounds away.
fn incoming(balance: &LightningBalance) -> Msat {
    match balance {
        LightningBalance::ClaimableOnChannelClose {
            inbound_htlc_rounded_msat,
            ..
        } => Msat(*inbound_htlc_rounded_msat),
        LightningBalance::MaybePreimageClaimableHTLC {
            amount_satoshis, ..
        } => Sat(*amount_satoshis).into(),
        _ => Msat(0),
    }
}

/// The balance of the open channels in `listed`, and whether `balances` holds funds outside them.
fn report(listed: &[Listed], balances: &BalanceDetails) -> BalanceReport {
    let is_open = |id: ChannelId| {
        listed
            .iter()
            .any(|channel| !channel.closing && channel.id == id)
    };
    let has_closing = listed.iter().any(|channel| channel.closing);
    let has_elsewhere = balances
        .lightning_balances
        .iter()
        .any(|balance| !is_open(channel_id(balance)));
    BalanceReport {
        balance: Balance::new(
            listed
                .iter()
                .filter(|channel| !channel.closing)
                .map(|channel| channel.outbound),
            balances
                .lightning_balances
                .iter()
                .filter(|balance| is_open(channel_id(balance)))
                .map(incoming),
        ),
        uncounted: has_closing
            || has_elsewhere
            || !balances.pending_balances_from_channel_closures.is_empty()
            || balances.total_onchain_balance_sats > 0,
        synced_at: None,
    }
}

impl Wallet {
    /// The balance as the node's chain view has it, which LDK Node's background sync keeps
    /// current, and when that view last synced.
    ///
    /// # Errors
    ///
    /// The runtime shuts down.
    pub async fn balance(&self) -> Result<BalanceReport, BalanceError> {
        self.blocking(|node| {
            // Channels first: a payment settling between the reads is missed, never counted twice.
            let listed: Vec<Listed> = node.list_channels().iter().map(Listed::from).collect();
            let status = node.status();
            let synced_at = synced_at(
                status
                    .latest_lightning_wallet_sync_timestamp
                    .map(Duration::from_secs),
                status
                    .latest_onchain_wallet_sync_timestamp
                    .map(Duration::from_secs),
            );
            BalanceReport {
                synced_at,
                ..report(&listed, &node.list_balances())
            }
        })
        .await
        .map_err(BalanceError::Shutdown)
    }
}

#[cfg(test)]
mod tests {
    use ldk_node::bitcoin::secp256k1::PublicKey;
    use ldk_node::lightning_types::payment::PaymentHash;

    use super::*;

    fn lsp() -> PublicKey {
        "02eec7245d6b7d2ccb30380bfbe2a3648cd7a942653f5aa340edcea1f283686619"
            .parse()
            .unwrap()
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

    fn open(channel: u8, outbound: u64) -> Listed {
        Listed {
            id: ChannelId([channel; 32]),
            outbound: Msat(outbound),
            closing: false,
        }
    }

    #[test]
    fn open_channels_are_spendable_and_their_incoming_htlcs_pending() {
        let report = report(
            &[open(1, 48_000_000)],
            &balances(vec![htlc_awaiting_preimage(1, 5)]),
        );
        let balance = Balance::new([Msat(48_000_000)], [Msat(5_000)]);
        assert_eq!(
            report,
            BalanceReport {
                balance,
                uncounted: false,
                synced_at: None,
            }
        );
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
        assert_eq!(incoming(&htlc), Msat(0));
    }

    #[test]
    fn a_closing_channel_is_left_out_and_flagged() {
        let closing = Listed {
            closing: true,
            ..open(1, 48_000_000)
        };
        let report = report(&[closing], &balances(Vec::new()));
        assert_eq!(
            report,
            BalanceReport {
                balance: Balance::new([], []),
                uncounted: true,
                synced_at: None,
            }
        );
    }

    #[test]
    fn funds_of_a_channel_no_longer_listed_are_flagged() {
        let report = report(&[], &balances(vec![htlc_awaiting_preimage(9, 5)]));
        assert_eq!(
            report,
            BalanceReport {
                balance: Balance::new([], []),
                uncounted: true,
                synced_at: None,
            }
        );
    }

    #[test]
    fn funds_on_chain_are_flagged() {
        let on_chain = BalanceDetails {
            total_onchain_balance_sats: 1,
            ..balances(Vec::new())
        };
        assert!(report(&[], &on_chain).uncounted);
    }

    #[test]
    fn each_balance_error_reports_its_kind() {
        assert_eq!(
            BalanceError::Shutdown(crate::cancelled()).kind(),
            ErrorKind::Transient
        );
    }
}
