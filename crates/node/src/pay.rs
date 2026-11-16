//! Spec 00, Fees the user sets: a send whose routing fee is held to the user's limit.

use std::fmt;
use std::thread;
use std::time::{Duration, Instant};

use ldk_node::lightning::events::PaymentFailureReason;
use ldk_node::lightning::ln::channelmanager::PaymentId;
use ldk_node::lightning::routing::router::RouteParametersConfig;
use ldk_node::lightning_invoice::Bolt11Invoice;
use ldk_node::lightning_types::payment::PaymentHash;
use ldk_node::payment::{PaymentDetails, PaymentStatus};
use ldk_node::{Event, NodeError};
use wallet_core::amount::Msat;
use wallet_core::fee_limit::MaxRoutingFee;

use crate::Wallet;
use crate::wait::WaitError;

/// How long a started node may take to reestablish its channel before a send gives up.
const RECONNECT: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(100);

/// Why LDK gave up on a payment, as it said, if it said.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Reason(Option<PaymentFailureReason>);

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

/// How a send ended, if `event` is its end.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Settled {
    Failed(Reason),
    Paid,
}

fn settled(event: &Event, payment_id: PaymentId) -> Option<Settled> {
    match event {
        Event::PaymentFailed {
            payment_id: id,
            reason,
            ..
        } if *id == payment_id => Some(Settled::Failed(Reason(*reason))),
        Event::PaymentSuccessful { payment_id: id, .. } if *id == payment_id => Some(Settled::Paid),
        _ => None,
    }
}

/// What the record of a sent payment says it cost.
fn sent(payment: &PaymentDetails) -> Option<Sent> {
    payment.amount_msat.map(|amount| Sent {
        amount: Msat(amount),
        fee: payment.fee_paid_msat.map(Msat),
    })
}

impl Wallet {
    /// Pays `invoice` with routing fees held to `max_fee`, blocking until the payment
    /// settles or an interrupt.
    ///
    /// # Errors
    ///
    /// The invoice has expired, there is no usable channel, the send is refused, no route
    /// within `max_fee` succeeds, or waiting fails.
    pub fn pay(&self, invoice: &Bolt11Invoice, max_fee: MaxRoutingFee) -> Result<Sent, PayError> {
        let payment_hash = invoice.payment_hash();
        if invoice.is_expired() {
            return Err(PayError::Expired { payment_hash });
        }
        self.usable(payment_hash)?;
        // Again: the invoice can expire during the wait.
        if invoice.is_expired() {
            return Err(PayError::Expired { payment_hash });
        }
        let route = RouteParametersConfig {
            max_total_routing_fee_msat: Some(max_fee.0.0),
            ..RouteParametersConfig::default()
        };
        let payment_id = self
            .node
            .bolt11_payment()
            .send(invoice, Some(route))
            .map_err(|source| PayError::Send {
                payment_hash,
                max_fee,
                source,
            })?;
        let settle = |event: &Event| {
            settled(event, payment_id).and_then(|settled| match settled {
                // A failure queued for an earlier attempt at this invoice, while this one is
                // still pending, is not this attempt's.
                Settled::Failed(_) => match self.node.payment(&payment_id) {
                    Ok(Some(payment)) if payment.status == PaymentStatus::Pending => None,
                    Ok(_) => Some(Ok(settled)),
                    Err(source) => Some(Err(PayError::Payment { payment_id, source })),
                },
                Settled::Paid => Some(Ok(settled)),
            })
        };
        if let Settled::Failed(reason) = self.wait(payment_hash, settle)? {
            return Err(PayError::Failed {
                payment_hash,
                max_fee,
                reason,
            });
        }
        self.node
            .payment(&payment_id)
            .map_err(|source| PayError::Payment { payment_id, source })?
            .as_ref()
            .and_then(sent)
            .ok_or(PayError::Unrecorded { payment_id })
    }

    /// Waits for a channel to be usable: a node just started routes nothing until its
    /// channel with the LSP is reestablished.
    fn usable(&self, payment_hash: PaymentHash) -> Result<(), PayError> {
        let deadline = Instant::now() + RECONNECT;
        loop {
            let channels = self.node.list_channels();
            if channels.is_empty() {
                return Err(PayError::NoChannel { payment_hash });
            }
            if channels.iter().any(|channel| channel.is_usable) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(PayError::Unusable {
                    payment_hash,
                    waited: RECONNECT,
                });
            }
            thread::sleep(POLL);
        }
    }
}

#[cfg(test)]
mod tests {
    use ldk_node::payment::{PaymentDirection, PaymentKind};

    use super::*;

    #[test]
    fn a_successful_send_is_paid() {
        let event = Event::PaymentSuccessful {
            payment_id: PaymentId([3; 32]),
            payment_hash: PaymentHash([1; 32]),
            payment_preimage: None,
            fee_paid_msat: Some(1_000),
            bolt12_invoice: None,
        };
        assert_eq!(settled(&event, PaymentId([3; 32])), Some(Settled::Paid));
    }

    #[test]
    fn a_failed_send_reports_why() {
        let event = Event::PaymentFailed {
            payment_id: PaymentId([3; 32]),
            payment_hash: None,
            reason: Some(PaymentFailureReason::RouteNotFound),
        };
        let failed = Settled::Failed(Reason(Some(PaymentFailureReason::RouteNotFound)));
        assert_eq!(settled(&event, PaymentId([3; 32])), Some(failed));
    }

    #[test]
    fn another_payment_settling_is_not_this_one() {
        let event = Event::PaymentFailed {
            payment_id: PaymentId([4; 32]),
            payment_hash: None,
            reason: None,
        };
        assert_eq!(settled(&event, PaymentId([3; 32])), None);
    }

    #[test]
    fn a_sent_payment_costs_its_amount_and_fee() {
        let payment = PaymentDetails {
            id: PaymentId([3; 32]),
            kind: PaymentKind::Bolt11 {
                hash: PaymentHash([1; 32]),
                preimage: None,
                secret: None,
                counterparty_skimmed_fee_msat: None,
            },
            amount_msat: Some(10_000_000),
            fee_paid_msat: Some(1_000),
            direction: PaymentDirection::Outbound,
            status: PaymentStatus::Succeeded,
            latest_update_timestamp: 0,
        };
        assert_eq!(
            sent(&payment),
            Some(Sent {
                amount: Msat(10_000_000),
                fee: Some(Msat(1_000))
            })
        );
    }

    #[test]
    fn an_unknown_reason_says_so() {
        assert_eq!(Reason(None).to_string(), "no reason given");
    }
}
