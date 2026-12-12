//! Spec 01, Invoices and sends: following an invoice or a send until a read says it ended,
//! with events only deciding when to read again.

use std::convert::Infallible;

use tender_core::amount::Msat;
use tender_core::error::ErrorKind;
use tender_core::invoice::Paid;

use crate::invoices::InvoiceState;
use crate::pay::{PayError, Reason, SendState};
use crate::wait::{EventsEnded, FailedBack, Next, Subscription, WalletEvent};
use crate::{InvoiceError, PaymentHash, Wallet};

/// What an event means to a follower of one payment hash.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Seen<A> {
    /// About it, and ends nothing.
    Aside(A),
    /// About it, and may have ended it.
    Ending,
    Other,
}

fn seen_invoice(event: WalletEvent, payment_hash: PaymentHash) -> Seen<FailedBack> {
    match event {
        WalletEvent::FailedBack {
            payment_hash: hash,
            reason,
        } if hash == payment_hash => Seen::Aside(reason),
        WalletEvent::InvoiceExpired { payment_hash: hash }
        | WalletEvent::PaymentReceived { payment_hash: hash }
            if hash == payment_hash =>
        {
            Seen::Ending
        }
        WalletEvent::FailedBack { .. }
        | WalletEvent::InvoiceExpired { .. }
        | WalletEvent::PaymentFailed { .. }
        | WalletEvent::PaymentReceived { .. }
        | WalletEvent::PaymentSucceeded { .. } => Seen::Other,
    }
}

fn seen_send(event: WalletEvent, payment_hash: PaymentHash) -> Seen<Infallible> {
    match event {
        WalletEvent::PaymentFailed {
            payment_hash: hash, ..
        }
        | WalletEvent::PaymentSucceeded { payment_hash: hash }
            if hash == payment_hash =>
        {
            Seen::Ending
        }
        WalletEvent::FailedBack { .. }
        | WalletEvent::InvoiceExpired { .. }
        | WalletEvent::PaymentFailed { .. }
        | WalletEvent::PaymentReceived { .. }
        | WalletEvent::PaymentSucceeded { .. } => Seen::Other,
    }
}

/// How an invoice ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InvoiceEnd {
    Expired,
    Paid(Paid),
}

fn invoice_end(state: InvoiceState) -> Option<InvoiceEnd> {
    match state {
        InvoiceState::Expired => Some(InvoiceEnd::Expired),
        InvoiceState::Open { .. } => None,
        InvoiceState::Paid(paid) => Some(InvoiceEnd::Paid(paid)),
    }
}

/// How a send ended; one tried again after a failure reads as pending, and is followed on.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SendEnd {
    Failed { reason: Option<Reason> },
    Succeeded { fee: Option<Msat> },
}

fn send_end(state: SendState) -> Option<SendEnd> {
    match state {
        SendState::Failed { reason } => Some(SendEnd::Failed { reason }),
        SendState::Pending => None,
        SendState::Succeeded { fee } => Some(SendEnd::Succeeded { fee }),
    }
}

#[derive(Debug, thiserror::Error)]
pub enum FollowError {
    #[error("following payment {payment_hash}")]
    Ended {
        payment_hash: PaymentHash,
        #[source]
        source: EventsEnded,
    },
    #[error(transparent)]
    Invoice(InvoiceError),
    #[error("the wallet made no invoice for payment {payment_hash}")]
    NoInvoice { payment_hash: PaymentHash },
    #[error("the wallet made no send for payment {payment_hash}")]
    NoSend { payment_hash: PaymentHash },
    #[error(transparent)]
    Payment(PayError),
}

impl FollowError {
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::Ended { source, .. } => source.kind(),
            Self::Invoice(error) => error.kind(),
            Self::NoInvoice { .. } | Self::NoSend { .. } => ErrorKind::Rule,
            Self::Payment(error) => error.kind(),
        }
    }
}

impl Wallet {
    /// Follows the invoice for `payment_hash` until it is paid or expires, passing each payment
    /// to it failed back while following to `aside`; the invoice stays open after one. One
    /// failed back among missed events is not passed on; the invoice's read names the latest.
    /// Dropping the future stops following.
    ///
    /// # Errors
    ///
    /// The wallet made no such invoice, it cannot be read, or the event loop ends first.
    pub async fn follow_invoice(
        &self,
        payment_hash: PaymentHash,
        mut aside: impl FnMut(FailedBack),
    ) -> Result<InvoiceEnd, FollowError> {
        // Subscribed before the read, so a change between the two is not missed.
        let mut events = self.subscribe();
        loop {
            let invoice = self
                .invoice(payment_hash)
                .await
                .map_err(FollowError::Invoice)?
                .ok_or(FollowError::NoInvoice { payment_hash })?;
            if let Some(end) = invoice_end(invoice.state()) {
                return Ok(end);
            }
            self.unless_ended(payment_hash)?;
            until_read(&mut events, payment_hash, seen_invoice, &mut aside).await;
        }
    }

    /// Follows the send for `payment_hash` until it succeeds or fails. A send the node refused
    /// as it began has no reason, and so does one first read between LDK Node marking it failed
    /// and the wallet recording why. Dropping the future stops following.
    ///
    /// # Errors
    ///
    /// The wallet made no such send, it cannot be read, or the event loop ends first.
    pub async fn follow_send(&self, payment_hash: PaymentHash) -> Result<SendEnd, FollowError> {
        let mut events = self.subscribe();
        loop {
            let payment = self
                .payment(payment_hash)
                .await
                .map_err(FollowError::Payment)?
                .ok_or(FollowError::NoSend { payment_hash })?;
            if let Some(end) = send_end(payment.state) {
                return Ok(end);
            }
            self.unless_ended(payment_hash)?;
            until_read(&mut events, payment_hash, seen_send, |never| match never {}).await;
        }
    }

    /// Fails following `payment_hash` once the event loop has ended.
    fn unless_ended(&self, payment_hash: PaymentHash) -> Result<(), FollowError> {
        self.events.ended().map_or(Ok(()), |source| {
            Err(FollowError::Ended {
                payment_hash,
                source,
            })
        })
    }
}

/// Waits on `events` until one may have ended `payment_hash`, some were missed, or none follow.
async fn until_read<A>(
    events: &mut Subscription,
    payment_hash: PaymentHash,
    seen: impl Fn(WalletEvent, PaymentHash) -> Seen<A>,
    mut aside: impl FnMut(A),
) {
    loop {
        match events.next().await {
            Next::Ended | Next::Lagged(_) => return,
            Next::Event(event) => match seen(event, payment_hash) {
                Seen::Aside(found) => aside(found),
                Seen::Ending => return,
                Seen::Other => {}
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use ldk_node::lightning::events::PaymentFailureReason;

    use super::*;
    use crate::wait::Refusal;

    const HASH: PaymentHash = PaymentHash([1; 32]);
    const OTHER: PaymentHash = PaymentHash([2; 32]);

    fn every_event(payment_hash: PaymentHash) -> [WalletEvent; 5] {
        [
            WalletEvent::FailedBack {
                payment_hash,
                reason: FailedBack::Refused(Refusal::Duplicate),
            },
            WalletEvent::InvoiceExpired { payment_hash },
            WalletEvent::PaymentFailed {
                payment_hash,
                reason: Reason(Some(PaymentFailureReason::RouteNotFound)),
            },
            WalletEvent::PaymentReceived { payment_hash },
            WalletEvent::PaymentSucceeded { payment_hash },
        ]
    }

    #[test]
    fn an_invoice_is_read_again_only_on_its_own_end_events() {
        let [failed_back, expired, failed, received, succeeded] = every_event(HASH);
        assert_eq!(seen_invoice(expired, HASH), Seen::Ending);
        assert_eq!(seen_invoice(received, HASH), Seen::Ending);
        assert_eq!(seen_invoice(failed, HASH), Seen::Other);
        assert_eq!(seen_invoice(succeeded, HASH), Seen::Other);
        assert_eq!(
            seen_invoice(failed_back, HASH),
            Seen::Aside(FailedBack::Refused(Refusal::Duplicate))
        );
        assert!(
            every_event(OTHER)
                .into_iter()
                .all(|event| seen_invoice(event, HASH) == Seen::Other)
        );
    }

    #[test]
    fn a_send_is_read_again_only_on_its_own_end_events() {
        let [failed_back, expired, failed, received, succeeded] = every_event(HASH);
        assert_eq!(seen_send(failed, HASH), Seen::Ending);
        assert_eq!(seen_send(succeeded, HASH), Seen::Ending);
        assert_eq!(seen_send(failed_back, HASH), Seen::Other);
        assert_eq!(seen_send(expired, HASH), Seen::Other);
        assert_eq!(seen_send(received, HASH), Seen::Other);
        assert!(
            every_event(OTHER)
                .into_iter()
                .all(|event| seen_send(event, HASH) == Seen::Other)
        );
    }

    #[test]
    fn only_a_read_that_is_not_open_or_pending_ends_a_follow() {
        let paid = Paid {
            received: Msat(1_000),
            withheld: Msat(0),
        };
        assert_eq!(invoice_end(InvoiceState::Open { failure: None }), None);
        assert_eq!(
            invoice_end(InvoiceState::Expired),
            Some(InvoiceEnd::Expired)
        );
        assert_eq!(
            invoice_end(InvoiceState::Paid(paid)),
            Some(InvoiceEnd::Paid(paid))
        );
        assert_eq!(send_end(SendState::Pending), None);
        let reason = Some(Reason(Some(PaymentFailureReason::RouteNotFound)));
        assert_eq!(
            send_end(SendState::Failed { reason }),
            Some(SendEnd::Failed { reason })
        );
        assert_eq!(
            send_end(SendState::Succeeded { fee: Some(Msat(1)) }),
            Some(SendEnd::Succeeded { fee: Some(Msat(1)) })
        );
    }
}
