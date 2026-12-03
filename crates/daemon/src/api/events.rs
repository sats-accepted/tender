//! Spec 01, The API: `/events`, every wallet event as a Server-Sent Event, to every client.

use std::convert::Infallible;

use axum::extract::State;
use axum::http::header::CONNECTION;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use futures_util::Stream;
use futures_util::stream;
use serde::Serialize;
use tokio::sync::watch;
use utoipa::ToSchema;
use wallet_node::{FailedBack, Next, Reason, Subscription, WalletEvent};

use super::Served;
use super::amount::MsatString;
use super::invoices;
use super::payments;
use super::problem::{Problem, ProblemDetails, WalletProblem};

/// Why a payment failed: `reason` names it, with what the LSP withheld and quoted where that is
/// why.
#[derive(Serialize, ToSchema)]
pub struct Failure {
    reason: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    withheld_msat: Option<MsatString>,
    #[serde(skip_serializing_if = "Option::is_none")]
    quoted_msat: Option<MsatString>,
}

impl From<FailedBack> for Failure {
    fn from(reason: FailedBack) -> Self {
        Self {
            reason: reason.code(),
            withheld_msat: reason.withheld().map(MsatString),
            quoted_msat: reason.quoted().map(MsatString),
        }
    }
}

impl From<Reason> for Failure {
    fn from(reason: Reason) -> Self {
        Self {
            reason: reason.code(),
            withheld_msat: None,
            quoted_msat: None,
        }
    }
}

/// An event's data: the resource it is about, by path, and why where a payment failed.
#[derive(Serialize, ToSchema)]
pub struct Changed {
    path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    failure: Option<Failure>,
}

/// A `lagged` event's data.
#[derive(Serialize, ToSchema)]
pub struct Lagged {
    /// How many events the client missed.
    missed: u64,
}

/// An event's type and data.
fn named(event: WalletEvent) -> (&'static str, Changed) {
    let changed = |path, failure| Changed { path, failure };
    match event {
        WalletEvent::FailedBack {
            payment_hash,
            reason,
        } => (
            "invoice_payment_failed",
            changed(invoices::path_of(payment_hash), Some(reason.into())),
        ),
        WalletEvent::InvoiceExpired { payment_hash } => (
            "invoice_expired",
            changed(invoices::path_of(payment_hash), None),
        ),
        WalletEvent::PaymentFailed {
            payment_hash,
            reason,
        } => (
            "payment_failed",
            changed(payments::path_of(payment_hash), Some(reason.into())),
        ),
        WalletEvent::PaymentReceived { payment_hash } => (
            "invoice_paid",
            changed(invoices::path_of(payment_hash), None),
        ),
        WalletEvent::PaymentSucceeded { payment_hash } => (
            "payment_succeeded",
            changed(payments::path_of(payment_hash), None),
        ),
    }
}

/// Where a stream's events come from.
pub trait Source {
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
    /// It told the client it fell behind, and ends.
    lagged: bool,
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
    let streaming = Streaming {
        events,
        stopping,
        lagged: false,
    };
    stream::unfold(streaming, |mut streaming| async move {
        if streaming.lagged {
            return None;
        }
        let next = tokio::select! {
            biased;
            _ = streaming.stopping.wait_for(|stopping| *stopping) => return None,
            next = streaming.events.next() => next,
        };
        match next {
            Next::Ended => None,
            Next::Event(event) => {
                let (name, changed) = named(event);
                Some((Ok(sse(name, &changed)), streaming))
            }
            Next::Lagged(missed) => {
                streaming.lagged = true;
                Some((Ok(sse("lagged", &Lagged { missed })), streaming))
            }
        }
    })
}

#[utoipa::path(
    get,
    path = "/events",
    responses(
        (
            status = OK,
            description = "Server-Sent Events: invoice_paid, invoice_expired, invoice_payment_failed, \
                           payment_succeeded and payment_failed, each with a Changed as its data, \
                           and lagged, with a Lagged, before the stream ends",
            content_type = "text/event-stream",
            body = String,
        ),
        (status = SERVICE_UNAVAILABLE, body = ProblemDetails, content_type = "application/problem+json"),
    )
)]
pub async fn subscribe(State(served): State<Served>) -> Response {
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

    use futures_util::StreamExt;
    use wallet_core::amount::Msat;
    use wallet_node::{PaymentHash, Refusal};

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

    #[test]
    fn a_stream_ends_with_the_wallets_loop() {
        assert_eq!(names(vec![PAID, Next::Ended, PAID], false).len(), 1);
    }

    #[test]
    fn a_stream_ends_as_the_daemon_begins_to_stop() {
        assert_eq!(names(vec![PAID, PAID], true), Vec::<String>::new());
    }
}
