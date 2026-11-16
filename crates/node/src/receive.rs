//! Spec 00, Liquidity: a receive through LSPS2, refused before any invoice
//! exists when the LSP's fee is over the user's limits.

use ldk_node::lightning::ln::channelmanager::PaymentId;
use ldk_node::lightning_invoice::{
    Bolt11Invoice, Bolt11InvoiceDescription, CreationError, Description,
};
use ldk_node::lightning_types::payment::PaymentHash;
use ldk_node::payment::{PaymentDetails, PaymentKind};
use ldk_node::{Event, NodeError};
use wallet_core::amount::Msat;
use wallet_core::fee_limit::{LiquidityFeeLimits, OpeningFeeCap};

use crate::Wallet;

#[derive(Debug, thiserror::Error)]
pub enum ReceiveError {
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
}

#[derive(Debug, thiserror::Error)]
pub enum WaitError {
    #[error("handling the node's events while waiting for payment {payment_hash}")]
    EventHandled {
        payment_hash: PaymentHash,
        #[source]
        source: NodeError,
    },
    #[error("stopped waiting for payment {payment_hash} on an interrupt")]
    Interrupted { payment_hash: PaymentHash },
    #[error("reading payment {payment_id} after it was received")]
    Payment {
        payment_id: PaymentId,
        #[source]
        source: NodeError,
    },
    #[error("starting a runtime to wait for payment {payment_hash}")]
    Runtime {
        payment_hash: PaymentHash,
        #[source]
        source: std::io::Error,
    },
    #[error("payment {payment_id} was received but the node has no record of it")]
    Unrecorded { payment_id: PaymentId },
}

/// A payment the wallet claimed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Received {
    pub amount: Msat,
    /// What the LSP kept for the channel it opened.
    pub withheld: Msat,
}

/// The payment's ID and the amount claimed, if `event` is the arrival of `payment_hash`.
fn received(event: &Event, payment_hash: PaymentHash) -> Option<(PaymentId, Msat)> {
    match event {
        Event::PaymentReceived {
            payment_id,
            payment_hash: hash,
            amount_msat,
            ..
        } if *hash == payment_hash => Some((*payment_id, Msat(*amount_msat))),
        _ => None,
    }
}

/// What the LSP kept of an inbound payment; LDK Node records a fee of zero as none.
fn withheld(payment: &PaymentDetails) -> Msat {
    match payment.kind {
        PaymentKind::Bolt11 {
            counterparty_skimmed_fee_msat,
            ..
        } => Msat(counterparty_skimmed_fee_msat.unwrap_or(0)),
        _ => Msat(0),
    }
}

impl Wallet {
    /// An invoice for `amount` through a JIT channel, bought only within `limits`.
    ///
    /// # Errors
    ///
    /// The description is too long, the LSP's fee is over the cap `limits` set, or buying
    /// the liquidity or making the invoice fails.
    pub fn receive(
        &self,
        amount: Msat,
        limits: &LiquidityFeeLimits,
        description: &str,
        expiry_secs: u32,
    ) -> Result<Bolt11Invoice, ReceiveError> {
        let cap = limits.opening_fee_cap(amount);
        let description = Description::new(description.to_string()).map_err(|source| {
            ReceiveError::Description {
                description: description.to_string(),
                source,
            }
        })?;
        self.node
            .bolt11_payment()
            .receive_via_jit_channel(
                amount.0,
                &Bolt11InvoiceDescription::Direct(description),
                expiry_secs,
                Some(cap.fee().0),
            )
            .map_err(|source| match source {
                NodeError::LiquidityFeeTooHigh => ReceiveError::FeeOverCap { amount, cap },
                NodeError::LiquidityRequestFailed | NodeError::LiquiditySourceUnavailable => {
                    ReceiveError::Liquidity {
                        amount,
                        cap,
                        source,
                    }
                }
                source => ReceiveError::Invoice { amount, source },
            })
    }

    /// Blocks until the payment for `invoice` is claimed, or until an interrupt. A payment
    /// LDK Node fails back is never reported, so it waits through one.
    ///
    /// # Errors
    ///
    /// An interrupt, or the node fails to hand over its events or the payment's record.
    pub fn wait_for_payment(&self, invoice: &Bolt11Invoice) -> Result<Received, WaitError> {
        let payment_hash = invoice.payment_hash();
        // LDK Node's `event_handled` blocks in place, which needs the multi-threaded runtime.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .map_err(|source| WaitError::Runtime {
                payment_hash,
                source,
            })?;
        runtime.block_on(async {
            tokio::select! {
                arrival = self.arrival(payment_hash) => arrival,
                // Without a handler an interrupt kills the process, so a failed one only waits on.
                () = async {
                    if tokio::signal::ctrl_c().await.is_err() {
                        std::future::pending::<()>().await;
                    }
                } => Err(WaitError::Interrupted { payment_hash }),
            }
        })
    }

    async fn arrival(&self, payment_hash: PaymentHash) -> Result<Received, WaitError> {
        loop {
            let event = self.node.next_event_async().await;
            // The record is read before the event is handled, so a failed read leaves it queued.
            let arrived = received(&event, payment_hash)
                .map(|(payment_id, amount)| {
                    self.node
                        .payment(&payment_id)
                        .map_err(|source| WaitError::Payment { payment_id, source })?
                        .ok_or(WaitError::Unrecorded { payment_id })
                        .map(|payment| Received {
                            amount,
                            withheld: withheld(&payment),
                        })
                })
                .transpose()?;
            self.node
                .event_handled()
                .map_err(|source| WaitError::EventHandled {
                    payment_hash,
                    source,
                })?;
            if let Some(received) = arrived {
                return Ok(received);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use ldk_node::payment::{PaymentDirection, PaymentStatus};

    use super::*;

    fn arrival(hash: [u8; 32]) -> Event {
        Event::PaymentReceived {
            payment_id: PaymentId([7; 32]),
            payment_hash: PaymentHash(hash),
            amount_msat: 49_000_000,
            custom_records: Vec::new(),
        }
    }

    fn inbound(skimmed: Option<u64>) -> PaymentDetails {
        PaymentDetails {
            id: PaymentId([7; 32]),
            kind: PaymentKind::Bolt11 {
                hash: PaymentHash([1; 32]),
                preimage: None,
                secret: None,
                counterparty_skimmed_fee_msat: skimmed,
            },
            amount_msat: Some(49_000_000),
            fee_paid_msat: None,
            direction: PaymentDirection::Inbound,
            status: PaymentStatus::Succeeded,
            latest_update_timestamp: 0,
        }
    }

    #[test]
    fn the_payment_for_the_invoice_is_received() {
        let received = received(&arrival([1; 32]), PaymentHash([1; 32]));
        assert_eq!(received, Some((PaymentId([7; 32]), Msat(49_000_000))));
    }

    #[test]
    fn a_payment_for_another_invoice_is_not() {
        assert_eq!(received(&arrival([2; 32]), PaymentHash([1; 32])), None);
    }

    #[test]
    fn the_fee_the_lsp_skimmed_is_withheld() {
        assert_eq!(withheld(&inbound(Some(1_000_000))), Msat(1_000_000));
    }

    #[test]
    fn no_skimmed_fee_is_none_withheld() {
        assert_eq!(withheld(&inbound(None)), Msat(0));
    }
}
