//! Spec 00, Liquidity: a receive over the channel when it has room, and otherwise through
//! LSPS2, refused before any invoice exists when the LSP's fee is over the user's limits.

use std::time::Duration;

use ldk_node::lightning_invoice::{
    Bolt11Invoice, Bolt11InvoiceDescription, CreationError, Description,
};
use ldk_node::lightning_types::payment::PaymentHash;
use ldk_node::payment::{PaymentDetails, PaymentDirection, PaymentKind, PaymentStatus};
use ldk_node::{Node, NodeError, PaymentReceiveFailureReason};
use tokio::task::JoinError;
use wallet_core::amount::Msat;
use wallet_core::fee_limit::{LiquidityFeeLimits, OpeningFeeCap};
use wallet_core::invoice::Paid;

use wallet_core::receive::{Route, route};

use crate::invoices;
use crate::wait::{FailedBack, Next, Subscription, WaitError, WalletEvent};
use crate::{Channels, Wallet};

#[derive(Debug, thiserror::Error)]
pub enum ReceiveError {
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
    #[error("the LSP's opening fee for {amount} is over {cap}")]
    FeeOverCap { amount: Msat, cap: OpeningFeeCap },
    #[error("making an invoice for {amount}")]
    Invoice {
        amount: Msat,
        #[source]
        source: NodeError,
    },
    #[error("buying inbound liquidity for {amount} from the LSP, within {cap}")]
    Liquidity {
        amount: Msat,
        cap: OpeningFeeCap,
        #[source]
        source: NodeError,
    },
    #[error("recording invoice {payment_hash} at {path}")]
    Record {
        payment_hash: PaymentHash,
        path: String,
        #[source]
        source: std::io::Error,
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

#[derive(Debug, thiserror::Error)]
pub enum ArrivalError {
    #[error("payment {payment_hash} arrived and was failed back: {reason:?}")]
    FailedBack {
        payment_hash: PaymentHash,
        reason: PaymentReceiveFailureReason,
    },
    /// Spec 00: the LSP is a counterparty, and what it delivers is checked against its quote.
    #[error(
        "payment {payment_hash} was failed back: the LSP withheld {withheld}, over the {quoted} \
         it quoted"
    )]
    Overcharged {
        payment_hash: PaymentHash,
        withheld: Msat,
        quoted: Msat,
    },
    /// A payment failed back may have been among them, and no store record says so.
    #[error("missed {missed} of the wallet's events while waiting for payment {payment_hash}")]
    Lagged {
        payment_hash: PaymentHash,
        missed: u64,
    },
    #[error("reading the node's payments while waiting for {payment_hash}")]
    Payments {
        payment_hash: PaymentHash,
        #[source]
        source: NodeError,
    },
    #[error("reading the node's payments while waiting for {payment_hash}: the runtime shut down")]
    Shutdown {
        payment_hash: PaymentHash,
        #[source]
        source: JoinError,
    },
    #[error("payment {payment_hash} was received but the node recorded no amount for it")]
    Unrecorded { payment_hash: PaymentHash },
    #[error(transparent)]
    Wait(#[from] WaitError),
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

/// The error for a payment failed back for `reason`: an overcharge is the LSP's, and named.
fn failed_back(payment_hash: PaymentHash, reason: FailedBack) -> ArrivalError {
    match reason {
        FailedBack::Overcharged { withheld, quoted } => ArrivalError::Overcharged {
            payment_hash,
            withheld,
            quoted,
        },
        FailedBack::Refused(reason) => ArrivalError::FailedBack {
            payment_hash,
            reason,
        },
    }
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
    /// channel bought only within `limits`. It is recorded in the data dir before it is
    /// returned.
    ///
    /// # Errors
    ///
    /// The description is too long, the channel does not become usable, the LSP's fee is
    /// over the cap `limits` set, buying the liquidity, making the invoice or recording it
    /// fails, or the runtime shuts down.
    pub async fn receive(
        &self,
        amount: Msat,
        limits: &LiquidityFeeLimits,
        description: &str,
        expiry_secs: u32,
    ) -> Result<Bolt11Invoice, ReceiveError> {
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
        let inbound = channels
            .iter()
            .filter(|channel| channel.is_usable)
            .map(|channel| Msat(channel.inbound_capacity_msat));
        let route = route(amount, inbound);
        let cap = limits.opening_fee_cap(amount);
        let data_dir = self.data_dir.clone();
        self.blocking(move |node| {
            let invoice = match route {
                Route::Channel => node
                    .bolt11_payment()
                    .receive(amount.0, &description, expiry_secs)
                    .map_err(|source| ReceiveError::ChannelInvoice { amount, source }),
                Route::Lsps2 => node
                    .bolt11_payment()
                    .receive_via_jit_channel(amount.0, &description, expiry_secs, Some(cap.fee().0))
                    .map_err(|source| match source {
                        NodeError::LiquidityFeeTooHigh => ReceiveError::FeeOverCap { amount, cap },
                        NodeError::LiquidityRequestFailed
                        | NodeError::LiquiditySourceUnavailable => ReceiveError::Liquidity {
                            amount,
                            cap,
                            source,
                        },
                        source => ReceiveError::Invoice { amount, source },
                    }),
            }?;
            // In the same blocking call, so no dropped future leaves an invoice unrecorded.
            invoices::record(&data_dir, &invoice).map_err(|source| ReceiveError::Record {
                payment_hash: invoice.payment_hash(),
                path: invoices::path(&data_dir, invoice.payment_hash())
                    .display()
                    .to_string(),
                source,
            })?;
            Ok(invoice)
        })
        .await
        .map_err(shutdown)?
    }

    /// Waits until the payment for `invoice` is claimed or failed back; a claim wins over a
    /// failed attempt. `events`, subscribed before the invoice was handed out, misses no
    /// failure. Dropping the future ends the wait.
    ///
    /// # Errors
    ///
    /// A payment failed back, the LSP's overcharge among them, events were missed with none
    /// claimed, the node's events or store fail, or the runtime shuts down.
    pub async fn wait_for_payment(
        &self,
        invoice: &Bolt11Invoice,
        events: Subscription,
    ) -> Result<Paid, ArrivalError> {
        let payment_hash = invoice.payment_hash();
        self.wait_until(payment_hash, events, async |next| {
            if let Some(Next::Event(event)) = next
                && event.payment_hash() != payment_hash
            {
                return Ok(None);
            }
            let payments = self
                .blocking(payments)
                .await
                .map_err(|source| ArrivalError::Shutdown {
                    payment_hash,
                    source,
                })?
                .map_err(|source| ArrivalError::Payments {
                    payment_hash,
                    source,
                })?;
            match (arrival(&payments, payment_hash), next) {
                (Some(Arrival::Claimed(paid)), _) => Ok(Some(paid)),
                (Some(Arrival::Unrecorded), _) => Err(ArrivalError::Unrecorded { payment_hash }),
                (None, Some(Next::Event(WalletEvent::FailedBack { reason, .. }))) => {
                    Err(failed_back(payment_hash, reason))
                }
                (None, Some(Next::Lagged(missed))) => Err(ArrivalError::Lagged {
                    payment_hash,
                    missed,
                }),
                (None, _) => Ok(None),
            }
        })
        .await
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
    fn an_lsp_withholding_more_than_it_quoted_overcharged() {
        let reason = PaymentReceiveFailureReason::ExcessiveSkimmedFee {
            counterparty_skimmed_fee_msat: 2_000_000,
            max_total_opening_fee_msat: 1_000_000,
        };
        let error = failed_back(PaymentHash([1; 32]), reason.into());
        assert!(matches!(
            error,
            ArrivalError::Overcharged {
                withheld: Msat(2_000_000),
                quoted: Msat(1_000_000),
                ..
            }
        ));
    }

    #[test]
    fn another_failure_is_reported_with_its_reason() {
        let error = failed_back(
            PaymentHash([1; 32]),
            PaymentReceiveFailureReason::DuplicatePayment.into(),
        );
        assert!(matches!(
            error,
            ArrivalError::FailedBack {
                reason: PaymentReceiveFailureReason::DuplicatePayment,
                ..
            }
        ));
    }
}
