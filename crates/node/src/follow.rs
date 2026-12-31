//! Spec 01, Invoices and sends: following an invoice or a send until a read says it ended or
//! the wallet's event says the invoice expired.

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
enum Seen<A, T> {
    /// About it, and ends nothing.
    Aside(A),
    /// About it, and may have ended it.
    Ending,
    /// About it, and ends it as this unless a read finds another end.
    Final(T),
    Other,
}

fn seen_invoice(event: WalletEvent, payment_hash: PaymentHash) -> Seen<FailedBack, InvoiceEnd> {
    match event {
        WalletEvent::FailedBack {
            payment_hash: hash,
            reason,
        } if hash == payment_hash => Seen::Aside(reason),
        WalletEvent::InvoiceExpired { payment_hash: hash } if hash == payment_hash => {
            Seen::Final(InvoiceEnd::Expired)
        }
        WalletEvent::PaymentReceived { payment_hash: hash } if hash == payment_hash => Seen::Ending,
        WalletEvent::ChannelClosed { .. }
        | WalletEvent::FailedBack { .. }
        | WalletEvent::InvoiceExpired { .. }
        | WalletEvent::OnchainPaymentBumpFailed { .. }
        | WalletEvent::OnchainPaymentConfirmed { .. }
        | WalletEvent::OnchainPaymentConfirming { .. }
        | WalletEvent::OnchainPaymentConflicted { .. }
        | WalletEvent::OnchainPaymentFailed { .. }
        | WalletEvent::OnchainReceived { .. }
        | WalletEvent::PaymentFailed { .. }
        | WalletEvent::PaymentReceived { .. }
        | WalletEvent::PaymentSucceeded { .. }
        | WalletEvent::SpliceInConfirmed { .. }
        | WalletEvent::SpliceInFailed { .. }
        | WalletEvent::SpliceInHeld { .. }
        | WalletEvent::SpliceInStarted { .. } => Seen::Other,
    }
}

fn seen_send(event: WalletEvent, payment_hash: PaymentHash) -> Seen<Infallible, SendEnd> {
    match event {
        WalletEvent::PaymentFailed {
            payment_hash: hash, ..
        }
        | WalletEvent::PaymentSucceeded { payment_hash: hash }
            if hash == payment_hash =>
        {
            Seen::Ending
        }
        WalletEvent::ChannelClosed { .. }
        | WalletEvent::FailedBack { .. }
        | WalletEvent::InvoiceExpired { .. }
        | WalletEvent::OnchainPaymentBumpFailed { .. }
        | WalletEvent::OnchainPaymentConfirmed { .. }
        | WalletEvent::OnchainPaymentConfirming { .. }
        | WalletEvent::OnchainPaymentConflicted { .. }
        | WalletEvent::OnchainPaymentFailed { .. }
        | WalletEvent::OnchainReceived { .. }
        | WalletEvent::PaymentFailed { .. }
        | WalletEvent::PaymentReceived { .. }
        | WalletEvent::PaymentSucceeded { .. }
        | WalletEvent::SpliceInConfirmed { .. }
        | WalletEvent::SpliceInFailed { .. }
        | WalletEvent::SpliceInHeld { .. }
        | WalletEvent::SpliceInStarted { .. } => Seen::Other,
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
        aside: impl FnMut(FailedBack),
    ) -> Result<InvoiceEnd, FollowError> {
        // Subscribed before the read, so a change between the two is not missed.
        let events = self.subscribe();
        let read = move || async move {
            self.invoice(payment_hash)
                .await
                .map_err(FollowError::Invoice)?
                .ok_or(FollowError::NoInvoice { payment_hash })
                .map(|invoice| invoice_end(invoice.state()))
        };
        let ended = || self.events.ended();
        follow(events, payment_hash, read, seen_invoice, aside, ended).await
    }

    /// Follows the send for `payment_hash` until it succeeds or fails. A send the node refused
    /// as it began has no reason, and so does one first read between LDK Node marking it failed
    /// and the wallet recording why. Dropping the future stops following.
    ///
    /// # Errors
    ///
    /// The wallet made no such send, it cannot be read, or the event loop ends first.
    pub async fn follow_send(&self, payment_hash: PaymentHash) -> Result<SendEnd, FollowError> {
        let events = self.subscribe();
        let read = move || async move {
            self.payment(payment_hash)
                .await
                .map_err(FollowError::Payment)?
                .ok_or(FollowError::NoSend { payment_hash })
                .map(|payment| send_end(payment.state))
        };
        let ended = || self.events.ended();
        let aside = |never: Infallible| match never {};
        follow(events, payment_hash, read, seen_send, aside, ended).await
    }
}

/// Once `ended` names why the loop ended, reads after each event that may have ended the
/// payment and after missed events, failing if it is open once no event follows. An event
/// that names the end gives it to a payment that read still finds open.
async fn follow<A, T: Copy, R>(
    mut events: Subscription,
    payment_hash: PaymentHash,
    read: impl Fn() -> R,
    seen: impl Fn(WalletEvent, PaymentHash) -> Seen<A, T>,
    mut aside: impl FnMut(A),
    ended: impl Fn() -> Option<EventsEnded>,
) -> Result<T, FollowError>
where
    R: Future<Output = Result<Option<T>, FollowError>>,
{
    loop {
        if let Some(end) = read().await? {
            return Ok(end);
        }
        if let Some(source) = ended() {
            loop {
                match until_read(&mut events, payment_hash, &seen, &mut aside).await {
                    Woke::Closed => break,
                    Woke::Final(end) => return Ok(read().await?.unwrap_or(end)),
                    Woke::MayHaveEnded => {
                        if let Some(end) = read().await? {
                            return Ok(end);
                        }
                    }
                }
            }
            return read().await?.ok_or(FollowError::Ended {
                payment_hash,
                source,
            });
        }
        match until_read(&mut events, payment_hash, &seen, &mut aside).await {
            Woke::Closed | Woke::MayHaveEnded => {}
            Woke::Final(end) => return Ok(read().await?.unwrap_or(end)),
        }
    }
}

/// Why a follower stopped waiting on its events.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Woke<T> {
    Closed,
    /// An event ended the payment as this, unless a read finds another end.
    Final(T),
    /// An event may have ended the payment, or some were missed.
    MayHaveEnded,
}

/// Waits on `events` until one may have ended `payment_hash`, some were missed, or none follow.
async fn until_read<A, T>(
    events: &mut Subscription,
    payment_hash: PaymentHash,
    seen: impl Fn(WalletEvent, PaymentHash) -> Seen<A, T>,
    mut aside: impl FnMut(A),
) -> Woke<T> {
    loop {
        match events.next().await {
            Next::Ended => return Woke::Closed,
            Next::Event(event) => match seen(event, payment_hash) {
                Seen::Aside(found) => aside(found),
                Seen::Ending => return Woke::MayHaveEnded,
                Seen::Final(end) => return Woke::Final(end),
                Seen::Other => {}
            },
            Next::Lagged(_) => return Woke::MayHaveEnded,
        }
    }
}

#[cfg(test)]
mod tests {
    use tender_ldk_engine::lightning::events::PaymentFailureReason;
    use tokio::sync::broadcast;

    use super::*;
    use crate::wait::Refusal;

    const HASH: PaymentHash = PaymentHash([1; 32]);
    const OTHER: PaymentHash = PaymentHash([2; 32]);

    fn every_event(payment_hash: PaymentHash) -> [WalletEvent; 15] {
        use tender_ldk_engine::bitcoin::Txid;
        use tender_ldk_engine::bitcoin::hashes::Hash as _;

        let txid = Txid::from_byte_array([0x11; 32]);
        let id = crate::OnchainSendId(payment_hash.0);
        [
            WalletEvent::ChannelClosed {
                channel_id: crate::ChannelId([0x22; 32]),
                closing_type: crate::ClosingType::LocalForce,
            },
            WalletEvent::FailedBack {
                payment_hash,
                reason: FailedBack::Refused(Refusal::Duplicate),
            },
            WalletEvent::InvoiceExpired { payment_hash },
            WalletEvent::OnchainPaymentConfirmed { id, txid },
            WalletEvent::OnchainPaymentConfirming { id, txid },
            WalletEvent::OnchainPaymentConflicted { id, txid },
            WalletEvent::OnchainPaymentFailed {
                id,
                reason: crate::OnchainSendFailure::PeerDisconnected,
            },
            WalletEvent::OnchainReceived {
                txid,
                status: crate::DepositConfirmation::Confirmed,
            },
            WalletEvent::PaymentFailed {
                payment_hash,
                reason: Reason(Some(PaymentFailureReason::RouteNotFound)),
            },
            WalletEvent::PaymentReceived { payment_hash },
            WalletEvent::PaymentSucceeded { payment_hash },
            WalletEvent::SpliceInConfirmed { txid },
            WalletEvent::SpliceInFailed {
                reason: crate::SpliceInFailure::Conflicted,
            },
            WalletEvent::SpliceInHeld {
                held: crate::HeldPart::FeeOverShare {
                    amount: Msat(600_000),
                    fee: Msat(221_000),
                    max_share: crate::MaxSpliceInFeeShare::default(),
                },
            },
            WalletEvent::SpliceInStarted { txid },
        ]
    }

    #[test]
    fn an_invoice_is_read_again_only_on_its_own_end_events() {
        let [
            channel_closed,
            failed_back,
            expired,
            onchain_confirmed,
            onchain_confirming,
            onchain_conflicted,
            onchain_failed,
            onchain_received,
            failed,
            received,
            succeeded,
            splice_confirmed,
            splice_failed,
            splice_held,
            splice_started,
        ] = every_event(HASH);
        assert_eq!(seen_invoice(channel_closed, HASH), Seen::Other);
        assert_eq!(
            seen_invoice(expired, HASH),
            Seen::Final(InvoiceEnd::Expired)
        );
        assert_eq!(seen_invoice(received, HASH), Seen::Ending);
        assert_eq!(seen_invoice(onchain_confirmed, HASH), Seen::Other);
        assert_eq!(seen_invoice(onchain_confirming, HASH), Seen::Other);
        assert_eq!(seen_invoice(onchain_conflicted, HASH), Seen::Other);
        assert_eq!(seen_invoice(onchain_failed, HASH), Seen::Other);
        assert_eq!(seen_invoice(onchain_received, HASH), Seen::Other);
        assert_eq!(seen_invoice(failed, HASH), Seen::Other);
        assert_eq!(seen_invoice(succeeded, HASH), Seen::Other);
        assert_eq!(seen_invoice(splice_confirmed, HASH), Seen::Other);
        assert_eq!(seen_invoice(splice_failed, HASH), Seen::Other);
        assert_eq!(seen_invoice(splice_held, HASH), Seen::Other);
        assert_eq!(seen_invoice(splice_started, HASH), Seen::Other);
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
        let [
            channel_closed,
            failed_back,
            expired,
            onchain_confirmed,
            onchain_confirming,
            onchain_conflicted,
            onchain_failed,
            onchain_received,
            failed,
            received,
            succeeded,
            splice_confirmed,
            splice_failed,
            splice_held,
            splice_started,
        ] = every_event(HASH);
        assert_eq!(seen_send(channel_closed, HASH), Seen::Other);
        assert_eq!(seen_send(failed, HASH), Seen::Ending);
        assert_eq!(seen_send(succeeded, HASH), Seen::Ending);
        assert_eq!(seen_send(failed_back, HASH), Seen::Other);
        assert_eq!(seen_send(expired, HASH), Seen::Other);
        assert_eq!(seen_send(onchain_confirmed, HASH), Seen::Other);
        assert_eq!(seen_send(onchain_confirming, HASH), Seen::Other);
        assert_eq!(seen_send(onchain_conflicted, HASH), Seen::Other);
        assert_eq!(seen_send(onchain_failed, HASH), Seen::Other);
        assert_eq!(seen_send(onchain_received, HASH), Seen::Other);
        assert_eq!(seen_send(received, HASH), Seen::Other);
        assert_eq!(seen_send(splice_confirmed, HASH), Seen::Other);
        assert_eq!(seen_send(splice_failed, HASH), Seen::Other);
        assert_eq!(seen_send(splice_held, HASH), Seen::Other);
        assert_eq!(seen_send(splice_started, HASH), Seen::Other);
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

    /// Never run: it compiles only while a follow's future is Send.
    #[expect(dead_code, reason = "a check at compile time")]
    fn a_follow_is_send(wallet: &Wallet) {
        fn send<F: Send>(_: F) {}
        send(wallet.follow_invoice(HASH, |_| {}));
        send(wallet.follow_send(HASH));
    }

    const PAID: Paid = Paid {
        received: Msat(1_000),
        withheld: Msat(0),
    };

    /// Follows `HASH` over `sent`, on a channel of `capacity`, and the loop's end, reads giving
    /// `reads` then open; with the number of reads and what it passed aside.
    fn follow_to_loop_end(
        capacity: usize,
        sent: &[WalletEvent],
        reads: &[Option<InvoiceEnd>],
    ) -> (Result<InvoiceEnd, FollowError>, usize, Vec<FailedBack>) {
        follow_past(0, capacity, sent, reads)
    }

    /// As `follow_to_loop_end`, with the loop still running the first `running` times asked.
    fn follow_past(
        running: usize,
        capacity: usize,
        sent: &[WalletEvent],
        reads: &[Option<InvoiceEnd>],
    ) -> (Result<InvoiceEnd, FollowError>, usize, Vec<FailedBack>) {
        let (sender, template) = broadcast::channel(capacity);
        for &event in sent {
            sender.send(event).unwrap();
        }
        drop(sender);
        let count = std::cell::Cell::new(0);
        let read = || {
            let read = reads.get(count.get()).copied().flatten();
            count.set(count.get() + 1);
            std::future::ready(Ok(read))
        };
        let mut asides = Vec::new();
        let asked = std::cell::Cell::new(0);
        let ended = || {
            let before = asked.replace(asked.get() + 1);
            (before >= running).then_some(EventsEnded::STOPPED)
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let followed = runtime.block_on(follow(
            Subscription::to(template),
            HASH,
            read,
            seen_invoice,
            |aside| asides.push(aside),
            ended,
        ));
        (followed, count.get(), asides)
    }

    #[test]
    fn a_payment_that_ends_as_the_loop_does_is_read_as_ended() {
        let received = WalletEvent::PaymentReceived { payment_hash: HASH };
        let (followed, reads, _) =
            follow_to_loop_end(16, &[received], &[None, Some(InvoiceEnd::Paid(PAID))]);
        assert_eq!(followed.unwrap(), InvoiceEnd::Paid(PAID));
        assert_eq!(reads, 2);
        let other = WalletEvent::PaymentReceived {
            payment_hash: OTHER,
        };
        let (followed, reads, _) =
            follow_to_loop_end(16, &[other], &[None, Some(InvoiceEnd::Expired)]);
        assert_eq!(followed.unwrap(), InvoiceEnd::Expired);
        assert_eq!(reads, 2);
    }

    #[test]
    fn an_invoice_read_open_after_its_expired_event_ends_as_expired() {
        let expired = WalletEvent::InvoiceExpired { payment_hash: HASH };
        for running in [0, 1] {
            let (followed, reads, _) = follow_past(running, 16, &[expired], &[]);
            assert_eq!(followed.unwrap(), InvoiceEnd::Expired);
            assert_eq!(reads, 2);
        }
    }

    #[test]
    fn an_invoice_read_paid_after_its_expired_event_ends_as_paid() {
        let expired = WalletEvent::InvoiceExpired { payment_hash: HASH };
        for running in [0, 1] {
            let (followed, reads, _) = follow_past(
                running,
                16,
                &[expired],
                &[None, Some(InvoiceEnd::Paid(PAID))],
            );
            assert_eq!(followed.unwrap(), InvoiceEnd::Paid(PAID));
            assert_eq!(reads, 2);
        }
    }

    #[test]
    fn another_invoices_expired_event_does_not_end_a_follow() {
        let expired = WalletEvent::InvoiceExpired {
            payment_hash: OTHER,
        };
        let (followed, reads, _) = follow_to_loop_end(16, &[expired], &[]);
        assert!(
            matches!(
                followed,
                Err(FollowError::Ended {
                    payment_hash: HASH,
                    ..
                })
            ),
            "{followed:?}"
        );
        assert_eq!(reads, 2);
    }

    #[test]
    fn a_payment_failed_back_after_one_that_ended_it_is_not_passed_aside() {
        let received = WalletEvent::PaymentReceived { payment_hash: HASH };
        let failed_back = WalletEvent::FailedBack {
            payment_hash: HASH,
            reason: FailedBack::Refused(Refusal::Duplicate),
        };
        let (followed, reads, asides) = follow_to_loop_end(
            16,
            &[received, failed_back],
            &[None, Some(InvoiceEnd::Paid(PAID))],
        );
        assert_eq!(followed.unwrap(), InvoiceEnd::Paid(PAID));
        assert_eq!(reads, 2);
        assert_eq!(asides, []);
    }

    #[test]
    fn a_payment_failed_back_after_missed_events_is_not_passed_aside_once_paid() {
        let received = WalletEvent::PaymentReceived { payment_hash: HASH };
        let failed_back = WalletEvent::FailedBack {
            payment_hash: HASH,
            reason: FailedBack::Refused(Refusal::Duplicate),
        };
        let (followed, reads, asides) = follow_to_loop_end(
            1,
            &[received, failed_back],
            &[None, Some(InvoiceEnd::Paid(PAID))],
        );
        assert_eq!(followed.unwrap(), InvoiceEnd::Paid(PAID));
        assert_eq!(reads, 2);
        assert_eq!(asides, []);
    }

    #[test]
    fn a_payment_still_open_once_the_loop_ends_fails_after_one_more_read() {
        let refused = FailedBack::Refused(Refusal::Duplicate);
        let failed_back = WalletEvent::FailedBack {
            payment_hash: HASH,
            reason: refused,
        };
        let (followed, reads, asides) = follow_to_loop_end(16, &[failed_back], &[]);
        let Err(FollowError::Ended {
            payment_hash: HASH,
            source,
        }) = followed
        else {
            panic!("{followed:?}");
        };
        assert!(std::error::Error::source(&source).is_none(), "{source:?}");
        assert_eq!(reads, 2);
        assert_eq!(asides, [refused]);
    }
}
