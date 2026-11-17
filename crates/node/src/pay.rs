//! Spec 00, Fees the user sets: a send whose routing fee is held to the user's limit.

use std::fmt;
use std::time::Duration;

use ldk_node::NodeError;
use ldk_node::lightning::events::PaymentFailureReason;
use ldk_node::lightning::ln::channelmanager::PaymentId;
use ldk_node::lightning::routing::router::RouteParametersConfig;
use ldk_node::lightning_invoice::Bolt11Invoice;
use ldk_node::lightning_types::payment::PaymentHash;
use ldk_node::payment::{PaymentDetails, PaymentStatus};
use tokio::task::JoinError;
use wallet_core::amount::Msat;
use wallet_core::fee_limit::MaxRoutingFee;

use crate::wait::WaitError;
use crate::{Channels, Wallet};

/// Why LDK gave up on a payment, as it said, if it said.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Reason(pub(crate) Option<PaymentFailureReason>);

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(reason) => write!(f, "{reason:?}"),
            None => f.write_str("no reason given"),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PayError {
    #[error("the invoice for payment {payment_hash} has expired")]
    Expired { payment_hash: PaymentHash },
    #[error("payment {payment_hash} failed within {max_fee}: {reason}")]
    Failed {
        payment_hash: PaymentHash,
        max_fee: MaxRoutingFee,
        reason: Reason,
    },
    #[error("no channel to send payment {payment_hash} over; receive first")]
    NoChannel { payment_hash: PaymentHash },
    #[error("reading payment {payment_id} after it was sent")]
    Payment {
        payment_id: PaymentId,
        #[source]
        source: NodeError,
    },
    /// LDK Node reports a send with no route within the fee, among others, as one failure.
    #[error("sending payment {payment_hash} within {max_fee}")]
    Send {
        payment_hash: PaymentHash,
        max_fee: MaxRoutingFee,
        #[source]
        source: NodeError,
    },
    #[error("sending payment {payment_hash}: the runtime shut down")]
    Shutdown {
        payment_hash: PaymentHash,
        #[source]
        source: JoinError,
    },
    #[error("payment {payment_id} was sent but the node has no record of its amount")]
    Unrecorded { payment_id: PaymentId },
    #[error(
        "the channel to the LSP was not usable within {waited:?} to send payment {payment_hash}"
    )]
    Unusable {
        payment_hash: PaymentHash,
        waited: Duration,
    },
    #[error(transparent)]
    Wait(#[from] WaitError),
}

/// A payment the wallet sent.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Sent {
    pub amount: Msat,
    /// Unknown for a payment LDK abandoned and saw claimed before it tracked the fee.
    pub fee: Option<Msat>,
}

/// How a send stands in the node's store.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Standing {
    Failed,
    Paid(Sent),
    Pending,
    /// Settled, but with no amount recorded.
    Unrecorded,
}

fn standing(payment: &PaymentDetails) -> Standing {
    match (payment.status, payment.amount_msat) {
        (PaymentStatus::Failed, _) => Standing::Failed,
        (PaymentStatus::Pending, _) => Standing::Pending,
        (PaymentStatus::Succeeded, Some(amount)) => Standing::Paid(Sent {
            amount: Msat(amount),
            fee: payment.fee_paid_msat.map(Msat),
        }),
        (PaymentStatus::Succeeded, None) => Standing::Unrecorded,
    }
}

impl Wallet {
    /// Pays `invoice` with routing fees held to `max_fee`, and waits until the payment
    /// settles. Dropping the future ends the wait, not the payment.
    ///
    /// # Errors
    ///
    /// The invoice has expired, there is no usable channel, the send is refused, no route
    /// within `max_fee` succeeds, waiting fails, or the runtime shuts down.
    pub async fn pay(
        &self,
        invoice: &Bolt11Invoice,
        max_fee: MaxRoutingFee,
    ) -> Result<Sent, PayError> {
        let payment_hash = invoice.payment_hash();
        if invoice.is_expired() {
            return Err(PayError::Expired { payment_hash });
        }
        let shutdown = |source| PayError::Shutdown {
            payment_hash,
            source,
        };
        match self.channels().await.map_err(shutdown)? {
            Channels::None => return Err(PayError::NoChannel { payment_hash }),
            Channels::Unusable { waited } => {
                return Err(PayError::Unusable {
                    payment_hash,
                    waited,
                });
            }
            Channels::Usable(_) => {}
        }
        // Again: the invoice can expire during the wait.
        if invoice.is_expired() {
            return Err(PayError::Expired { payment_hash });
        }
        let route = RouteParametersConfig {
            max_total_routing_fee_msat: Some(max_fee.0.0),
            ..RouteParametersConfig::default()
        };
        // An earlier attempt at this invoice has the same ID; its failure is not this one's.
        self.events.forget(&PaymentId(payment_hash.0));
        let sending = invoice.clone();
        let payment_id = self
            .blocking(move |node| node.bolt11_payment().send(&sending, Some(route)))
            .await
            .map_err(shutdown)?
            .map_err(|source| PayError::Send {
                payment_hash,
                max_fee,
                source,
            })?;
        // The store, not an event, says how it stands: a failure left queued for an
        // earlier attempt at this invoice finds this attempt still pending.
        self.wait_until(payment_hash, async || {
            let payment = self
                .blocking(move |node| node.payment(&payment_id))
                .await
                .map_err(shutdown)?
                .map_err(|source| PayError::Payment { payment_id, source })?
                .ok_or(PayError::Unrecorded { payment_id })?;
            match standing(&payment) {
                // The store marks it failed before its event, which carries the reason, arrives.
                Standing::Failed => match self.events.take_failure(&payment_id) {
                    Some(reason) => Err(PayError::Failed {
                        payment_hash,
                        max_fee,
                        reason,
                    }),
                    None => Ok(None),
                },
                Standing::Paid(sent) => Ok(Some(sent)),
                Standing::Pending => Ok(None),
                Standing::Unrecorded => Err(PayError::Unrecorded { payment_id }),
            }
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use ldk_node::payment::{PaymentDirection, PaymentKind};

    use super::*;

    fn outbound(status: PaymentStatus, amount_msat: Option<u64>) -> PaymentDetails {
        PaymentDetails {
            id: PaymentId([3; 32]),
            kind: PaymentKind::Bolt11 {
                hash: PaymentHash([1; 32]),
                preimage: None,
                secret: None,
                counterparty_skimmed_fee_msat: None,
            },
            amount_msat,
            fee_paid_msat: Some(1_000),
            direction: PaymentDirection::Outbound,
            status,
            latest_update_timestamp: 0,
        }
    }

    #[test]
    fn a_sent_payment_costs_its_amount_and_fee() {
        let paid = Sent {
            amount: Msat(10_000_000),
            fee: Some(Msat(1_000)),
        };
        assert_eq!(
            standing(&outbound(PaymentStatus::Succeeded, Some(10_000_000))),
            Standing::Paid(paid)
        );
    }

    #[test]
    fn a_send_still_pending_is_waited_on() {
        assert_eq!(
            standing(&outbound(PaymentStatus::Pending, Some(10_000_000))),
            Standing::Pending
        );
    }

    #[test]
    fn a_failed_send_is_failed() {
        assert_eq!(
            standing(&outbound(PaymentStatus::Failed, Some(10_000_000))),
            Standing::Failed
        );
    }

    #[test]
    fn a_settled_send_with_no_amount_is_unrecorded() {
        assert_eq!(
            standing(&outbound(PaymentStatus::Succeeded, None)),
            Standing::Unrecorded
        );
    }

    #[test]
    fn an_unknown_reason_says_so() {
        assert_eq!(Reason(None).to_string(), "no reason given");
    }
}
