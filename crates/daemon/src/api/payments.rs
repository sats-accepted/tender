//! Spec 01, The API: `/payments`, the wallet's sends, each to one invoice.

use std::str::FromStr;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::header::LOCATION;
use axum::http::{HeaderName, StatusCode};
use wallet_api::{
    Fee, MsatString, NewPayment, Payment as PaymentResource, PaymentState, ProblemDetails,
};
use wallet_core::amount::Msat;
use wallet_core::fee_limit::{MaxRoutingFee, MissingRoutingFee};
use wallet_node::{Attempt, Bolt11Invoice, Payment, PaymentHash, SendState};

use super::Served;
use super::body::Body;
use super::events::reason_wire;
use super::invoices::payment_hash;
use super::problem::{Field, HttpProblem, Problem, RequestField, WalletProblem};

fn payment_wire(payment: Payment) -> PaymentResource {
    let (state, fee_msat, failure) = match payment.state {
        SendState::Failed { reason } => {
            (PaymentState::Failed, Fee::NotYet, reason.map(reason_wire))
        }
        SendState::Pending => (PaymentState::Pending, Fee::NotYet, None),
        SendState::Succeeded { fee: None } => (PaymentState::Succeeded, Fee::Unknown, None),
        SendState::Succeeded { fee: Some(fee) } => {
            (PaymentState::Succeeded, Fee::Known(MsatString(fee)), None)
        }
    };
    PaymentResource {
        payment_hash: payment.payment_hash.to_string(),
        amount_msat: payment.amount.map(MsatString),
        state,
        fee_msat,
        failure,
    }
}

pub(super) fn path_of(payment_hash: PaymentHash) -> String {
    format!("/payments/{payment_hash}")
}

/// The routing-fee limit for `request`, the daemon's when it names none.
fn max_fee(
    request: &NewPayment,
    default: Option<MaxRoutingFee>,
) -> Result<MaxRoutingFee, MissingRoutingFee> {
    let given = request
        .max_routing_fee_msat
        .as_ref()
        .map(|fee| MaxRoutingFee(fee.0));
    MaxRoutingFee::resolve(given, default)
}

#[utoipa::path(
    post,
    path = "/payments",
    request_body = NewPayment,
    responses(
        (status = CREATED, description = "The first send to the invoice", body = PaymentResource, headers(("Location" = String))),
        (status = OK, description = "A failed send to the invoice, tried again", body = PaymentResource, headers(("Location" = String))),
        (status = BAD_REQUEST, body = ProblemDetails, content_type = "application/problem+json"),
        (status = CONFLICT, body = ProblemDetails, content_type = "application/problem+json"),
        (status = PAYLOAD_TOO_LARGE, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNSUPPORTED_MEDIA_TYPE, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNPROCESSABLE_ENTITY, body = ProblemDetails, content_type = "application/problem+json"),
        (status = INTERNAL_SERVER_ERROR, body = ProblemDetails, content_type = "application/problem+json"),
        (status = SERVICE_UNAVAILABLE, body = ProblemDetails, content_type = "application/problem+json"),
    )
)]
pub(super) async fn create(
    State(served): State<Served>,
    Body(request): Body<NewPayment>,
) -> Result<(StatusCode, [(HeaderName, String); 1], Json<PaymentResource>), Problem> {
    let invoice = Bolt11Invoice::from_str(request.bolt11.trim())
        .map_err(|error| Problem::http_because(HttpProblem::InvoiceUnparseable, &error))?;
    let max_fee = max_fee(&request, served.defaults.routing).map_err(|error| {
        Problem::wallet_of(WalletProblem::LimitMissing, error.kind())
            .with(Field::Limit(RequestField::RoutingFeeMsat))
    })?;
    let amount = request.amount_msat.as_ref().map(|amount| amount.0);
    let payment_hash = invoice.payment_hash();
    let status = match served.wallet.send(&invoice, amount, max_fee).await? {
        Attempt::Again => StatusCode::OK,
        Attempt::First => StatusCode::CREATED,
    };
    // Built from the request, not read back: the send may settle before a read, and a failed
    // read would answer an error for a send the node already has.
    let payment = Payment {
        payment_hash,
        amount: invoice.amount_milli_satoshis().map(Msat).or(amount),
        state: SendState::Pending,
    };
    Ok((
        status,
        [(LOCATION, path_of(payment_hash))],
        Json(payment_wire(payment)),
    ))
}

#[utoipa::path(
    get,
    path = "/payments/{payment_hash}",
    params(("payment_hash" = String, Path, description = "The invoice's payment hash, as lowercase hex")),
    responses(
        (status = OK, body = PaymentResource),
        (status = NOT_FOUND, body = ProblemDetails, content_type = "application/problem+json"),
        (status = INTERNAL_SERVER_ERROR, body = ProblemDetails, content_type = "application/problem+json"),
        (status = SERVICE_UNAVAILABLE, body = ProblemDetails, content_type = "application/problem+json"),
    )
)]
pub(super) async fn read(
    State(served): State<Served>,
    Path(hex): Path<String>,
) -> Result<Json<PaymentResource>, Problem> {
    let not_found = || Problem::http(HttpProblem::NotFound);
    let payment_hash = payment_hash(&hex).ok_or_else(not_found)?;
    let payment = served
        .wallet
        .payment(payment_hash)
        .await?
        .ok_or_else(not_found)?;
    Ok(Json(payment_wire(payment)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(state: SendState) -> serde_json::Value {
        serde_json::to_value(payment_wire(Payment {
            payment_hash: PaymentHash([7; 32]),
            amount: Some(Msat(10_000_000)),
            state,
        }))
        .unwrap()
    }

    #[test]
    fn a_send_names_its_fee_only_once_it_succeeded() {
        let pending = read(SendState::Pending);
        assert_eq!(pending["state"], "pending");
        assert!(pending.get("fee_msat").is_none());
        assert!(
            read(SendState::Failed { reason: None })
                .get("fee_msat")
                .is_none()
        );
        let paid = read(SendState::Succeeded {
            fee: Some(Msat(1_000)),
        });
        assert_eq!(paid["state"], "succeeded");
        assert_eq!(paid["fee_msat"], "1000");
    }

    #[test]
    fn a_failed_send_says_why_where_the_wallet_recorded_it() {
        let reason = wallet_node::Reason::from_str("route_not_found").unwrap();
        let failed = read(SendState::Failed {
            reason: Some(reason),
        });
        assert_eq!(
            failed["failure"],
            serde_json::json!({"reason": "route_not_found"})
        );
        assert!(
            read(SendState::Failed { reason: None })
                .get("failure")
                .is_none()
        );
        assert!(read(SendState::Pending).get("failure").is_none());
    }

    #[test]
    fn a_fee_ldk_does_not_know_is_null() {
        let paid = read(SendState::Succeeded { fee: None });
        assert_eq!(paid.get("fee_msat"), Some(&serde_json::Value::Null));
    }

    #[test]
    fn a_routing_limit_the_request_leaves_out_is_the_daemons() {
        let request: NewPayment = serde_json::from_str(r#"{"bolt11":"lnbcrt1"}"#).unwrap();
        let default = MaxRoutingFee(Msat(5_000));
        assert_eq!(max_fee(&request, Some(default)), Ok(default));
        assert_eq!(max_fee(&request, None), Err(MissingRoutingFee));
    }
}
