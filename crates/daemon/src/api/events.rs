//! Spec 01, The API: `/events`, every wallet event as a Server-Sent Event, to every client.

use std::convert::Infallible;

use axum::extract::State;
use axum::http::header::CONNECTION;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use futures_util::Stream;
use futures_util::stream;
use serde::Serialize;
use tender_api::{
    Changed, EVENT_CHANNEL_CLOSED, EVENT_INVOICE_EXPIRED, EVENT_INVOICE_PAID,
    EVENT_INVOICE_PAYMENT_FAILED, EVENT_LAGGED, EVENT_ONCHAIN_PAYMENT_BUMP_FAILED,
    EVENT_ONCHAIN_PAYMENT_CONFIRMED, EVENT_ONCHAIN_PAYMENT_CONFIRMING,
    EVENT_ONCHAIN_PAYMENT_CONFLICTED, EVENT_ONCHAIN_PAYMENT_FAILED, EVENT_ONCHAIN_RECEIVED,
    EVENT_PAYMENT_FAILED, EVENT_PAYMENT_SUCCEEDED, EVENT_SPLICE_IN_CONFIRMED,
    EVENT_SPLICE_IN_FAILED, EVENT_SPLICE_IN_HELD, EVENT_SPLICE_IN_STARTED, Failure,
    HeldPart as WireHeldPart, Lagged, MsatString, ProblemDetails,
};
use tender_node::{
    FailedBack, HeldPart, Next, OnchainSendFailure, Reason, SpliceInFailure, Subscription,
    WalletEvent,
};
use tokio::sync::watch;

use super::Served;
use super::activity::closing_type_wire;
use super::invoices;
use super::onchain_payments;
use super::payments;
use super::problem::{Problem, WalletProblem};

pub(super) fn failed_back_wire(reason: FailedBack) -> Failure {
    Failure {
        reason: reason.code().to_string(),
        withheld_msat: reason.withheld().map(MsatString),
        quoted_msat: reason.quoted().map(MsatString),
    }
}

pub(super) fn reason_wire(reason: Reason) -> Failure {
    Failure {
        reason: reason.as_send_failure().code().to_string(),
        withheld_msat: None,
        quoted_msat: None,
    }
}

pub(super) fn onchain_send_failure_wire(reason: OnchainSendFailure) -> Failure {
    Failure {
        reason: reason.code().to_string(),
        withheld_msat: None,
        quoted_msat: None,
    }
}

fn splice_in_failure_wire(reason: SpliceInFailure) -> Failure {
    Failure {
        reason: reason.code().to_string(),
        withheld_msat: None,
        quoted_msat: None,
    }
}

fn held_part_wire(held: HeldPart) -> WireHeldPart {
    match held {
        HeldPart::FeeOverLimit {
            amount,
            estimate,
            limit,
        } => WireHeldPart::FeeOverLimit {
            amount_msat: MsatString(amount),
            estimate_sat_per_vb: estimate.get(),
            limit_sat_per_vb: limit.0.get(),
        },
        HeldPart::FeeOverShare {
            amount,
            fee,
            max_share,
        } => WireHeldPart::FeeOverShare {
            amount_msat: MsatString(amount),
            fee_msat: MsatString(fee),
            max_share_percent: max_share.percent(),
        },
    }
}

/// An event's type and data.
#[expect(clippy::too_many_lines, reason = "one arm per event type")]
fn named(event: WalletEvent) -> (&'static str, Changed) {
    let changed = |path, failure| Changed {
        path,
        failure,
        held: None,
        bump_id: None,
        channel_id: None,
        closing_type: None,
    };
    match event {
        WalletEvent::ChannelClosed {
            channel_id,
            closing_type,
        } => (
            EVENT_CHANNEL_CLOSED,
            Changed {
                channel_id: Some(channel_id.to_string()),
                closing_type: Some(closing_type_wire(closing_type)),
                ..changed("/channels".to_string(), None)
            },
        ),
        WalletEvent::FailedBack {
            payment_hash,
            reason,
        } => (
            EVENT_INVOICE_PAYMENT_FAILED,
            changed(
                invoices::path_of(payment_hash),
                Some(failed_back_wire(reason)),
            ),
        ),
        WalletEvent::InvoiceExpired { payment_hash } => (
            EVENT_INVOICE_EXPIRED,
            changed(invoices::path_of(payment_hash), None),
        ),
        WalletEvent::OnchainPaymentBumpFailed {
            id,
            bump_id,
            reason,
        } => (
            EVENT_ONCHAIN_PAYMENT_BUMP_FAILED,
            Changed {
                bump_id: Some(bump_id.to_string()),
                ..changed(
                    onchain_payments::path_of(id),
                    Some(onchain_send_failure_wire(reason)),
                )
            },
        ),
        WalletEvent::OnchainPaymentConfirmed { id, .. } => (
            EVENT_ONCHAIN_PAYMENT_CONFIRMED,
            changed(onchain_payments::path_of(id), None),
        ),
        WalletEvent::OnchainPaymentConfirming { id, .. } => (
            EVENT_ONCHAIN_PAYMENT_CONFIRMING,
            changed(onchain_payments::path_of(id), None),
        ),
        WalletEvent::OnchainPaymentConflicted { id, .. } => (
            EVENT_ONCHAIN_PAYMENT_CONFLICTED,
            changed(onchain_payments::path_of(id), None),
        ),
        WalletEvent::OnchainPaymentFailed { id, reason } => (
            EVENT_ONCHAIN_PAYMENT_FAILED,
            changed(
                onchain_payments::path_of(id),
                Some(onchain_send_failure_wire(reason)),
            ),
        ),
        WalletEvent::OnchainReceived { .. } => (
            EVENT_ONCHAIN_RECEIVED,
            changed("/balance".to_string(), None),
        ),
        WalletEvent::PaymentFailed {
            payment_hash,
            reason,
        } => (
            EVENT_PAYMENT_FAILED,
            changed(payments::path_of(payment_hash), Some(reason_wire(reason))),
        ),
        WalletEvent::PaymentReceived { payment_hash } => (
            EVENT_INVOICE_PAID,
            changed(invoices::path_of(payment_hash), None),
        ),
        WalletEvent::PaymentSucceeded { payment_hash } => (
            EVENT_PAYMENT_SUCCEEDED,
            changed(payments::path_of(payment_hash), None),
        ),
        WalletEvent::SpliceInConfirmed { .. } => (
            EVENT_SPLICE_IN_CONFIRMED,
            changed("/balance".to_string(), None),
        ),
        WalletEvent::SpliceInFailed { reason } => (
            EVENT_SPLICE_IN_FAILED,
            changed("/balance".to_string(), Some(splice_in_failure_wire(reason))),
        ),
        WalletEvent::SpliceInHeld { held } => (
            EVENT_SPLICE_IN_HELD,
            Changed {
                held: Some(held_part_wire(held)),
                ..changed("/balance".to_string(), None)
            },
        ),
        WalletEvent::SpliceInStarted { .. } => (
            EVENT_SPLICE_IN_STARTED,
            changed("/balance".to_string(), None),
        ),
    }
}

/// Where a stream's events come from.
trait Source {
    fn next(&mut self) -> impl Future<Output = Next> + Send;
}

impl Source for Subscription {
    fn next(&mut self) -> impl Future<Output = Next> + Send {
        Subscription::next(self)
    }
}

/// What the stream still has to read from.
struct Streaming<S> {
    events: S,
    stopping: watch::Receiver<bool>,
}

fn sse(name: &'static str, data: &impl Serialize) -> Event {
    // Serializing these types to JSON cannot fail.
    Event::default()
        .event(name)
        .data(serde_json::to_string(data).unwrap_or_default())
}

/// The events from `events` until the wallet's loop ends, the client falls behind (told by a
/// `lagged` event), or the daemon begins to stop.
fn streamed<S: Source + Send + 'static>(
    events: S,
    stopping: watch::Receiver<bool>,
) -> impl Stream<Item = Result<Event, Infallible>> + Send {
    let streaming = Streaming { events, stopping };
    // `None` after `lagged`: the subscription must not outlive it.
    stream::unfold(Some(streaming), |streaming| async move {
        let mut streaming = streaming?;
        let next = tokio::select! {
            biased;
            _ = streaming.stopping.wait_for(|stopping| *stopping) => return None,
            next = streaming.events.next() => next,
        };
        match next {
            Next::Ended => None,
            Next::Event(event) => {
                let (name, changed) = named(event);
                Some((Ok(sse(name, &changed)), Some(streaming)))
            }
            Next::Lagged(missed) => Some((Ok(sse(EVENT_LAGGED, &Lagged { missed })), None)),
        }
    })
}

#[utoipa::path(
    get,
    path = "/events",
    responses(
        (
            status = OK,
            description = "Server-Sent Events: channel_closed, invoice_paid, invoice_expired, invoice_payment_failed, \
                           payment_succeeded, payment_failed, onchain_received, splice_in_started, \
                           splice_in_held, splice_in_confirmed, splice_in_failed, \
                           onchain_payment_bump_failed, onchain_payment_confirming, \
                           onchain_payment_confirmed, onchain_payment_conflicted and \
                           onchain_payment_failed, each with a Changed as its data, and lagged, \
                           with a Lagged, before the stream ends",
            content_type = "text/event-stream",
            body = String,
        ),
        (status = SERVICE_UNAVAILABLE, body = ProblemDetails, content_type = "application/problem+json"),
    )
)]
pub(super) async fn subscribe(State(served): State<Served>) -> Response {
    // Subscribed first, so the loop cannot end unseen between the check and the stream.
    let events = served.wallet.subscribe();
    if let Some(ended) = served.wallet.events_ended() {
        return Problem::wallet(WalletProblem::EventsEnded, ended.kind(), &ended).into_response();
    }
    let stream = Sse::new(streamed(events, served.stopping)).keep_alive(KeepAlive::default());
    // An ended stream closes its connection too, which is how a client falls behind: told, and
    // disconnected.
    ([(CONNECTION, "close")], stream).into_response()
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Arc;

    use futures_util::StreamExt;
    use tender_core::amount::Msat;
    use tender_node::{OnchainSendId, PaymentHash, Refusal, UserSpliceId};

    use super::*;

    const HASH: PaymentHash = PaymentHash([7; 32]);

    fn json(event: WalletEvent) -> (&'static str, serde_json::Value) {
        let (name, changed) = named(event);
        (name, serde_json::to_value(changed).unwrap())
    }

    #[test]
    fn an_invoice_paid_names_the_invoice_by_path() {
        let (name, data) = json(WalletEvent::PaymentReceived { payment_hash: HASH });
        assert_eq!(name, "invoice_paid");
        assert_eq!(
            data,
            serde_json::json!({"path": format!("/invoices/{}", "07".repeat(32))})
        );
    }

    #[test]
    fn an_lsp_overcharge_names_what_it_withheld_and_quoted() {
        let (name, data) = json(WalletEvent::FailedBack {
            payment_hash: HASH,
            reason: FailedBack::Overcharged {
                withheld: Msat(2_000_000),
                quoted: Msat(1_000_000),
            },
        });
        assert_eq!(name, "invoice_payment_failed");
        assert_eq!(
            data["failure"],
            serde_json::json!({
                "reason": "lsp_overcharged",
                "withheld_msat": "2000000",
                "quoted_msat": "1000000"
            })
        );
    }

    #[test]
    fn a_refusal_names_only_what_it_has() {
        let (_, data) = json(WalletEvent::FailedBack {
            payment_hash: HASH,
            reason: FailedBack::Refused(Refusal::UnexpectedFee { withheld: Msat(5) }),
        });
        assert_eq!(
            data["failure"],
            serde_json::json!({"reason": "unexpected_skimmed_fee", "withheld_msat": "5"})
        );
        let (_, data) = json(WalletEvent::FailedBack {
            payment_hash: HASH,
            reason: FailedBack::Refused(Refusal::Other),
        });
        assert_eq!(data["failure"], serde_json::json!({"reason": "other"}));
    }

    #[test]
    fn an_invoice_that_expired_names_the_invoice_by_path() {
        let (name, data) = json(WalletEvent::InvoiceExpired { payment_hash: HASH });
        assert_eq!(name, "invoice_expired");
        assert_eq!(data["path"], format!("/invoices/{}", "07".repeat(32)));
        assert!(data.get("failure").is_none());
    }

    #[test]
    fn a_send_that_succeeded_names_the_send_by_path() {
        let (name, data) = json(WalletEvent::PaymentSucceeded { payment_hash: HASH });
        assert_eq!(name, "payment_succeeded");
        assert_eq!(data["path"], format!("/payments/{}", "07".repeat(32)));
    }

    #[test]
    fn onchain_payment_events_name_the_send_by_path_and_any_failure_reason() {
        use tender_node::bitcoin::Txid;
        use tender_node::bitcoin::hashes::Hash as _;

        let id = OnchainSendId([0x09; 32]);
        let path = format!("/onchain-payments/{}", "09".repeat(32));
        let txid = Txid::from_byte_array([0xcd; 32]);
        for (event, expected_name) in [
            (
                WalletEvent::OnchainPaymentConfirmed { id, txid },
                "onchain_payment_confirmed",
            ),
            (
                WalletEvent::OnchainPaymentConfirming { id, txid },
                "onchain_payment_confirming",
            ),
            (
                WalletEvent::OnchainPaymentConflicted { id, txid },
                "onchain_payment_conflicted",
            ),
        ] {
            let (name, data) = json(event);
            assert_eq!(name, expected_name);
            assert_eq!(data, serde_json::json!({"path": path}));
        }
        let (name, data) = json(WalletEvent::OnchainPaymentFailed {
            id,
            reason: OnchainSendFailure::PeerDisconnected,
        });
        assert_eq!(name, "onchain_payment_failed");
        assert_eq!(
            data,
            serde_json::json!({
                "path": path,
                "failure": {"reason": "peer_disconnected"}
            })
        );
        let (name, data) = json(WalletEvent::OnchainPaymentBumpFailed {
            id,
            bump_id: UserSpliceId(0xab),
            reason: OnchainSendFailure::FeeRateTooLow,
        });
        assert_eq!(name, "onchain_payment_bump_failed");
        assert_eq!(
            data,
            serde_json::json!({
                "path": path,
                "failure": {"reason": "fee_rate_too_low"},
                "bump_id": "000000000000000000000000000000ab"
            })
        );
    }

    #[test]
    fn onchain_received_names_the_balance() {
        use tender_node::DepositConfirmation;
        use tender_node::bitcoin::Txid;
        use tender_node::bitcoin::hashes::Hash as _;

        let txid = Txid::from_byte_array([0xcd; 32]);
        for status in [
            DepositConfirmation::Unconfirmed,
            DepositConfirmation::Confirmed,
        ] {
            let (name, data) = json(WalletEvent::OnchainReceived { txid, status });
            assert_eq!(name, "onchain_received");
            assert_eq!(data, serde_json::json!({"path": "/balance"}));
        }
    }

    #[test]
    fn splice_in_events_name_the_balance_and_any_failure_reason() {
        use tender_node::bitcoin::Txid;
        use tender_node::bitcoin::hashes::Hash as _;

        let txid = Txid::from_byte_array([0xab; 32]);
        let (name, data) = json(WalletEvent::SpliceInStarted { txid });
        assert_eq!(name, "splice_in_started");
        assert_eq!(data, serde_json::json!({"path": "/balance"}));

        let (name, data) = json(WalletEvent::SpliceInConfirmed { txid });
        assert_eq!(name, "splice_in_confirmed");
        assert_eq!(data, serde_json::json!({"path": "/balance"}));

        let (name, data) = json(WalletEvent::SpliceInFailed {
            reason: SpliceInFailure::Conflicted,
        });
        assert_eq!(name, "splice_in_failed");
        assert_eq!(
            data,
            serde_json::json!({"path": "/balance", "failure": {"reason": "conflicted"}})
        );
    }

    #[test]
    fn splice_in_held_names_the_balance_and_carries_the_held_part() {
        let (name, data) = json(WalletEvent::SpliceInHeld {
            held: HeldPart::FeeOverShare {
                amount: tender_node::Msat(600_000),
                fee: tender_node::Msat(221_000),
                max_share: tender_node::MaxSpliceInFeeShare::default(),
            },
        });
        assert_eq!(name, "splice_in_held");
        assert_eq!(
            data,
            serde_json::json!({"path": "/balance", "held": {"reason": "fee_over_share", "amount_msat": "600000", "fee_msat": "221000", "max_share_percent": 30}})
        );

        let (name, data) = json(WalletEvent::SpliceInHeld {
            held: HeldPart::FeeOverLimit {
                amount: tender_node::Msat(50_000_000),
                estimate: "5".parse().unwrap(),
                limit: "4".parse().unwrap(),
            },
        });
        assert_eq!(name, "splice_in_held");
        assert_eq!(
            data,
            serde_json::json!({"path": "/balance", "held": {"reason": "fee_over_limit", "amount_msat": "50000000", "estimate_sat_per_vb": 5, "limit_sat_per_vb": 4}})
        );
    }

    /// Events from a list, then the loop's end.
    struct Listed(VecDeque<Next>);

    impl Source for Listed {
        fn next(&mut self) -> impl Future<Output = Next> + Send {
            std::future::ready(self.0.pop_front().unwrap_or(Next::Ended))
        }
    }

    fn names(listed: Vec<Next>, stopping: bool) -> Vec<String> {
        let (_stop, stopping) = watch::channel(stopping);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(
            streamed(Listed(listed.into()), stopping)
                .map(|event| format!("{:?}", event.unwrap()))
                .collect(),
        )
    }

    const PAID: Next = Next::Event(WalletEvent::PaymentReceived { payment_hash: HASH });

    #[test]
    fn a_client_that_falls_behind_is_told_and_its_stream_ends() {
        let streamed = names(vec![PAID, Next::Lagged(3), PAID], false);
        assert_eq!(streamed.len(), 2);
        assert!(streamed[1].contains("lagged"), "{streamed:?}");
    }

    /// Listed events, with an `Arc` clone that lives as long as this source.
    struct Holding {
        listed: Listed,
        _held: Arc<()>,
    }

    impl Source for Holding {
        fn next(&mut self) -> impl Future<Output = Next> + Send {
            self.listed.next()
        }
    }

    #[test]
    fn a_client_that_falls_behind_loses_its_subscription_as_it_is_told() {
        let held = Arc::new(());
        let source = Holding {
            listed: Listed(vec![Next::Lagged(3), PAID].into()),
            _held: Arc::clone(&held),
        };
        let (_stop, stopping) = watch::channel(false);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let mut stream = std::pin::pin!(streamed(source, stopping));
            let lagged = format!("{:?}", stream.next().await.unwrap().unwrap());
            assert!(lagged.contains("lagged"), "{lagged}");
            assert_eq!(Arc::strong_count(&held), 1);
            assert!(stream.next().await.is_none());
        });
    }

    #[test]
    fn a_stream_ends_with_the_wallets_loop() {
        assert_eq!(names(vec![PAID, Next::Ended, PAID], false).len(), 1);
    }

    #[test]
    fn a_closed_channel_names_itself_and_how_it_closed() {
        let (name, data) = json(WalletEvent::ChannelClosed {
            channel_id: tender_node::ChannelId([1; 32]),
            closing_type: tender_node::ClosingType::LocalForce,
        });
        assert_eq!(name, "channel_closed");
        assert_eq!(
            data,
            serde_json::json!({
                "path": "/channels",
                "channel_id": "01".repeat(32),
                "closing_type": "local_force"
            })
        );
    }

    #[test]
    fn a_stream_ends_as_the_daemon_begins_to_stop() {
        assert_eq!(names(vec![PAID, PAID], true), Vec::<String>::new());
    }
}
