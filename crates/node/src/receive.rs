//! Spec 00, Liquidity: a receive over the channel when it has room, and otherwise through
//! LSPS2, refused before any invoice exists when it is over the channel's inbound HTLC maximum
//! or the LSP's fee is over the user's limit.

use std::collections::HashSet;
use std::time::Duration;

use ldk_node::lightning_invoice::{
    Bolt11Invoice, Bolt11InvoiceDescription, CreationError, Description,
};
use ldk_node::lightning_types::payment::PaymentHash;
use ldk_node::payment::{PaymentDetails, PaymentDirection, PaymentKind, PaymentStatus};
use ldk_node::{Node, NodeError};
use tender_core::amount::Msat;
use tender_core::error::ErrorKind;
use tender_core::fee_limit::MaxLiquidityFee;
use tender_core::invoice::{Paid, deadline};
use tokio::task::JoinError;

use tender_core::receive::{self, Inbound, Route, RouteError, route};

use crate::invoices;
use crate::store::StoreError;
use crate::{Channels, Wallet};

#[derive(Debug, thiserror::Error)]
pub enum ReceiveError {
    #[error("{amount} is over {limit}, the most the channel to the LSP takes for now")]
    AboveChannelLimit { amount: Msat, limit: Msat },
    #[error("the receive amount is zero")]
    AmountZero,
    #[error("making an invoice for {amount} over the channel")]
    ChannelInvoice {
        amount: Msat,
        #[source]
        source: NodeError,
    },
    #[error("the description {description:?} does not fit in an invoice")]
    Description {
        description: String,
        #[source]
        source: CreationError,
    },
    #[error("the LSP's opening fee for {amount} is over {limit} or the amount")]
    FeeOverLimit {
        amount: Msat,
        limit: MaxLiquidityFee,
    },
    #[error("making an invoice for {amount}")]
    Invoice {
        amount: Msat,
        #[source]
        source: NodeError,
    },
    #[error("buying inbound liquidity for {amount} from the LSP, within {limit}")]
    Liquidity {
        amount: Msat,
        limit: MaxLiquidityFee,
        #[source]
        source: NodeError,
    },
    #[error(
        "buying inbound liquidity for {amount} from the LSP, within {limit}: the LSP is unreachable"
    )]
    LspUnavailable {
        amount: Msat,
        limit: MaxLiquidityFee,
        #[source]
        source: NodeError,
    },
    #[error("making an invoice for {amount}: the node is not running")]
    NotRunning {
        amount: Msat,
        #[source]
        source: NodeError,
    },
    #[error("invoice {payment_hash} was made but not recorded")]
    Record {
        payment_hash: PaymentHash,
        #[source]
        source: StoreError,
    },
    #[error("making an invoice for {amount}: the runtime shut down")]
    Shutdown {
        amount: Msat,
        #[source]
        source: JoinError,
    },
    #[error("the channel to the LSP was not usable within {waited:?} to receive {amount}")]
    Unusable { amount: Msat, waited: Duration },
}

impl ReceiveError {
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::AboveChannelLimit { .. }
            | Self::AmountZero
            | Self::Description { .. }
            | Self::FeeOverLimit { .. } => ErrorKind::Rule,
            Self::ChannelInvoice { .. } | Self::Invoice { .. } | Self::Record { .. } => {
                ErrorKind::Internal
            }
            Self::Liquidity { .. }
            | Self::LspUnavailable { .. }
            | Self::NotRunning { .. }
            | Self::Shutdown { .. }
            | Self::Unusable { .. } => ErrorKind::Transient,
        }
    }
}

/// A payment the node's store records as claimed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Arrival {
    Claimed(Paid),
    /// Claimed, with no amount recorded.
    Unrecorded,
}

/// The payment for `payment_hash`, once the node's store records one as claimed. A payer can
/// retry after a failure, so a failure is the event's to say, never the store's.
pub(crate) fn arrival(payments: &[PaymentDetails], payment_hash: PaymentHash) -> Option<Arrival> {
    payments.iter().find_map(
        |payment| match (&payment.kind, payment.direction, payment.status) {
            (
                PaymentKind::Bolt11 {
                    hash,
                    counterparty_skimmed_fee_msat,
                    ..
                },
                PaymentDirection::Inbound,
                PaymentStatus::Succeeded,
            ) if *hash == payment_hash => Some(payment.amount_msat.map_or(
                Arrival::Unrecorded,
                // LDK Node records a fee of zero as none.
                |amount| {
                    Arrival::Claimed(Paid {
                        received: Msat(amount),
                        withheld: Msat(counterparty_skimmed_fee_msat.unwrap_or(0)),
                    })
                },
            )),
            _ => None,
        },
    )
}

/// The payment hashes the node's store records a claim for, as [`arrival`] finds them.
pub(crate) fn claimed(payments: &[PaymentDetails]) -> HashSet<PaymentHash> {
    payments
        .iter()
        .filter_map(
            |payment| match (&payment.kind, payment.direction, payment.status) {
                (
                    PaymentKind::Bolt11 { hash, .. },
                    PaymentDirection::Inbound,
                    PaymentStatus::Succeeded,
                ) => Some(*hash),
                _ => None,
            },
        )
        .collect()
}

/// Every payment in the store, across its pages.
pub(crate) fn payments(node: &Node) -> Result<Vec<PaymentDetails>, NodeError> {
    let mut payments = Vec::new();
    let mut token = None;
    loop {
        let page = node.list_payments(token)?;
        payments.extend(page.payments);
        match page.next_page_token {
            Some(next) => token = Some(next),
            None => return Ok(payments),
        }
    }
}

impl Wallet {
    /// An invoice for `amount`: over a channel with room for it, or else through a JIT
    /// channel bought only within the wallet's liquidity-fee limit. It is recorded in the data
    /// dir before it is returned.
    ///
    /// # Errors
    ///
    /// The amount is zero, the description is too long, the channel does not become usable, the
    /// amount is over the channel's inbound HTLC maximum, the LSP's fee is over the limit,
    /// buying the liquidity, making the invoice or recording it fails, or the runtime shuts down.
    pub async fn receive(
        &self,
        amount: Msat,
        description: &str,
        expiry_secs: u32,
    ) -> Result<Bolt11Invoice, ReceiveError> {
        receive::amount(amount).map_err(|_| ReceiveError::AmountZero)?;
        let description = Description::new(description.to_string())
            .map(Bolt11InvoiceDescription::Direct)
            .map_err(|source| ReceiveError::Description {
                description: description.to_string(),
                source,
            })?;
        // A channel that does not come back is refused, not replaced by a second one.
        let shutdown = |source| ReceiveError::Shutdown { amount, source };
        let channels = match self.channels().await.map_err(shutdown)? {
            Channels::None => Vec::new(),
            Channels::Unusable { waited } => return Err(ReceiveError::Unusable { amount, waited }),
            Channels::Usable(channels) => channels,
        };
        let inbound: Vec<_> = channels
            .iter()
            .filter(|channel| channel.is_usable)
            // LDK knows the maximum once the peer has accepted the channel, before it is usable.
            .filter_map(|channel| {
                channel.inbound_htlc_maximum_msat.map(|maximum| Inbound {
                    room: Msat(channel.inbound_capacity_msat),
                    htlc_maximum: Msat(maximum),
                })
            })
            .collect();
        let route = route(amount, &inbound).map_err(|error| match error {
            RouteError::AboveChannelLimit { limit } => {
                ReceiveError::AboveChannelLimit { amount, limit }
            }
            RouteError::AmountZero => ReceiveError::AmountZero,
        })?;
        let limit = self.max_liquidity_fee;
        let store = self.store.clone();
        // Reserved before the blocking call so sending after recording never blocks or fails.
        let deadline_permit = self.events.reserve_deadline().await;
        self.blocking(move |node| {
            let invoice = match route {
                Route::Channel => node
                    .bolt11_payment()
                    .receive(amount.0, &description, expiry_secs)
                    .map_err(|source| match source {
                        NodeError::NotRunning => ReceiveError::NotRunning { amount, source },
                        source => ReceiveError::ChannelInvoice { amount, source },
                    }),
                Route::Lsps2 => node
                    .bolt11_payment()
                    .receive_via_jit_channel(amount.0, &description, expiry_secs)
                    .map_err(|source| match source {
                        NodeError::LiquidityFeeTooHigh => {
                            ReceiveError::FeeOverLimit { amount, limit }
                        }
                        NodeError::LiquidityRequestFailed => ReceiveError::Liquidity {
                            amount,
                            limit,
                            source,
                        },
                        NodeError::LiquiditySourceUnavailable => ReceiveError::LspUnavailable {
                            amount,
                            limit,
                            source,
                        },
                        NodeError::NotRunning => ReceiveError::NotRunning { amount, source },
                        source => ReceiveError::Invoice { amount, source },
                    }),
            }?;
            // In the same blocking call, so no dropped future leaves an invoice unrecorded or
            // unwatched.
            invoices::record(&store, &invoice).map_err(|source| ReceiveError::Record {
                payment_hash: invoice.payment_hash(),
                source,
            })?;
            // A loop that has ended leaves no permit and raises no event, which its end says.
            if let (Some(permit), Some(ends)) =
                (deadline_permit, invoice.expires_at().and_then(deadline))
            {
                permit.send(invoice.payment_hash(), ends);
            }
            Ok(invoice)
        })
        .await
        .map_err(shutdown)?
    }
}

#[cfg(test)]
mod tests {
    use ldk_node::lightning::ln::channelmanager::PaymentId;

    use super::*;

    fn inbound(hash: [u8; 32], status: PaymentStatus, skimmed: Option<u64>) -> PaymentDetails {
        PaymentDetails {
            id: PaymentId([7; 32]),
            kind: PaymentKind::Bolt11 {
                hash: PaymentHash(hash),
                preimage: None,
                secret: None,
                counterparty_skimmed_fee_msat: skimmed,
            },
            amount_msat: Some(49_000_000),
            fee_paid_msat: None,
            direction: PaymentDirection::Inbound,
            status,
            latest_update_timestamp: 0,
        }
    }

    #[test]
    fn a_claimed_payment_is_received_with_the_fee_withheld() {
        let payments = [inbound([1; 32], PaymentStatus::Succeeded, Some(1_000_000))];
        let received = arrival(&payments, PaymentHash([1; 32]));
        let expected = Paid {
            received: Msat(49_000_000),
            withheld: Msat(1_000_000),
        };
        assert_eq!(received, Some(Arrival::Claimed(expected)));
    }

    #[test]
    fn no_skimmed_fee_is_none_withheld() {
        let payments = [inbound([1; 32], PaymentStatus::Succeeded, None)];
        let withheld = match arrival(&payments, PaymentHash([1; 32])) {
            Some(Arrival::Claimed(paid)) => Some(paid.withheld),
            _ => None,
        };
        assert_eq!(withheld, Some(Msat(0)));
    }

    #[test]
    fn a_payment_pending_or_failed_is_not_yet_received() {
        for status in [PaymentStatus::Pending, PaymentStatus::Failed] {
            assert!(arrival(&[inbound([1; 32], status, None)], PaymentHash([1; 32])).is_none());
        }
    }

    #[test]
    fn a_retry_that_succeeded_is_received_past_a_failed_attempt() {
        let failed = inbound([1; 32], PaymentStatus::Failed, None);
        let paid = PaymentDetails {
            id: PaymentId([8; 32]),
            ..inbound([1; 32], PaymentStatus::Succeeded, None)
        };
        assert!(matches!(
            arrival(&[failed, paid], PaymentHash([1; 32])),
            Some(Arrival::Claimed(_))
        ));
    }

    #[test]
    fn a_hash_is_claimed_exactly_when_its_arrival_is_found() {
        let mut outbound = inbound([4; 32], PaymentStatus::Succeeded, None);
        outbound.direction = PaymentDirection::Outbound;
        let payments = [
            inbound([1; 32], PaymentStatus::Succeeded, Some(1)),
            inbound([2; 32], PaymentStatus::Pending, None),
            inbound([3; 32], PaymentStatus::Failed, None),
            outbound,
        ];
        let claimed = claimed(&payments);
        for hash in [[1; 32], [2; 32], [3; 32], [4; 32], [5; 32]] {
            let hash = PaymentHash(hash);
            assert_eq!(
                claimed.contains(&hash),
                arrival(&payments, hash).is_some(),
                "{hash}"
            );
        }
    }

    #[test]
    fn a_payment_for_another_invoice_is_not_the_one() {
        let payments = [inbound([2; 32], PaymentStatus::Succeeded, None)];
        assert!(arrival(&payments, PaymentHash([1; 32])).is_none());
    }

    #[test]
    fn an_outbound_payment_is_not_the_one() {
        let mut payment = inbound([1; 32], PaymentStatus::Succeeded, None);
        payment.direction = PaymentDirection::Outbound;
        assert!(arrival(&[payment], PaymentHash([1; 32])).is_none());
    }

    #[test]
    fn each_receive_error_reports_its_kind() {
        let amount = Msat(1_000);
        let limit = MaxLiquidityFee(Msat(500));
        let cases = [
            (
                ReceiveError::AboveChannelLimit {
                    amount,
                    limit: Msat(500),
                },
                ErrorKind::Rule,
            ),
            (ReceiveError::AmountZero, ErrorKind::Rule),
            (
                ReceiveError::ChannelInvoice {
                    amount,
                    source: NodeError::InvoiceCreationFailed,
                },
                ErrorKind::Internal,
            ),
            (
                ReceiveError::Description {
                    description: "x".repeat(700),
                    source: CreationError::DescriptionTooLong,
                },
                ErrorKind::Rule,
            ),
            (
                ReceiveError::FeeOverLimit { amount, limit },
                ErrorKind::Rule,
            ),
            (
                ReceiveError::Invoice {
                    amount,
                    source: NodeError::InvoiceCreationFailed,
                },
                ErrorKind::Internal,
            ),
            (
                ReceiveError::Liquidity {
                    amount,
                    limit,
                    source: NodeError::LiquidityRequestFailed,
                },
                ErrorKind::Transient,
            ),
            (
                ReceiveError::LspUnavailable {
                    amount,
                    limit,
                    source: NodeError::LiquiditySourceUnavailable,
                },
                ErrorKind::Transient,
            ),
            (
                ReceiveError::NotRunning {
                    amount,
                    source: NodeError::NotRunning,
                },
                ErrorKind::Transient,
            ),
            (
                ReceiveError::Record {
                    payment_hash: PaymentHash([1; 32]),
                    source: StoreError::Newer {
                        path: "/wallet/wallet.sqlite".to_string(),
                        found: 2,
                        known: 1,
                    },
                },
                ErrorKind::Internal,
            ),
            (
                ReceiveError::Shutdown {
                    amount,
                    source: crate::cancelled(),
                },
                ErrorKind::Transient,
            ),
            (
                ReceiveError::Unusable {
                    amount,
                    waited: Duration::from_secs(30),
                },
                ErrorKind::Transient,
            ),
        ];
        for (error, expected) in cases {
            assert_eq!(error.kind(), expected, "{error}");
        }
    }
}
