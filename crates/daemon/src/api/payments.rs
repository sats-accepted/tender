//! Spec 01, The API: `/payments`, the wallet's sends, each to one invoice.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::header::LOCATION;
use axum::http::{HeaderName, StatusCode};
use tender_api::time::rfc3339;
use tender_api::{
    Fee, MsatString, NewPayment, Payment as PaymentResource, PaymentPreflight, PaymentState,
    PreflightAttempt, PreflightFit as WirePreflightFit, ProblemDetails,
    RoutingFeeEstimate as WireRoutingFeeEstimate,
};
use tender_core::amount::Msat;
use tender_core::fee_limit::MaxRoutingFee;
use tender_core::scan::description_of;
use tender_node::{
    Attempt, Bolt11Invoice, Payment, PaymentHash, PreflightDetail, PreflightFit,
    RoutingFeeEstimate, SendPreflight, SendState,
};

use super::Served;
use super::body::Body;
use super::events::reason_wire;
use super::invoices::payment_hash;
use super::problem::{HttpProblem, Problem};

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

/// How much a send is to pay.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Sizing {
    All,
    /// The amount named, or the invoice's own.
    Named(Option<Msat>),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
enum NotSizing {
    #[error("`all` and `amount_msat` cannot both be given")]
    AllWithAmount,
    #[error("only `POST /payments` takes `all`")]
    AllWithoutSend,
}

fn named(request: &NewPayment) -> Result<(Sizing, Option<MaxRoutingFee>), NotSizing> {
    let amount = request.amount_msat.map(|amount| amount.0);
    let sizing = match (request.all, amount) {
        (true, Some(_)) => return Err(NotSizing::AllWithAmount),
        (true, None) => Sizing::All,
        (false, amount) => Sizing::Named(amount),
    };
    let max_fee = request.max_routing_fee_msat.map(|fee| MaxRoutingFee(fee.0));
    Ok((sizing, max_fee))
}

fn malformed(error: NotSizing) -> Problem {
    Problem::http_because(HttpProblem::MalformedBody, &error)
}

/// As [`named`], for the routes that send nothing.
fn named_amount(request: &NewPayment) -> Result<(Option<Msat>, Option<MaxRoutingFee>), NotSizing> {
    match named(request)? {
        (Sizing::All, _) => Err(NotSizing::AllWithoutSend),
        (Sizing::Named(amount), max_fee) => Ok((amount, max_fee)),
    }
}

fn preflight_wire(invoice: &Bolt11Invoice, preflight: SendPreflight) -> PaymentPreflight {
    let (amount, limit, fit, max_fee) = match preflight.detail {
        PreflightDetail::Amountless { limit } => (None, limit, None, None),
        PreflightDetail::Sized {
            amount,
            headroom,
            max_fee,
        } => (
            Some(amount),
            headroom.map(|headroom| headroom.limit),
            headroom.map(|headroom| match headroom.fit {
                PreflightFit::Fits => WirePreflightFit::Fits,
                PreflightFit::OverWithFee => WirePreflightFit::OverWithFee,
            }),
            Some(max_fee.0),
        ),
    };
    PaymentPreflight {
        payment_hash: invoice.payment_hash().to_string(),
        description: description_of(invoice),
        expires_at: invoice.expires_at().map(rfc3339),
        attempt: match preflight.attempt {
            Attempt::Again => PreflightAttempt::Again,
            Attempt::First => PreflightAttempt::First,
        },
        amount_msat: amount.map(MsatString),
        limit_msat: limit.map(MsatString),
        fit,
        max_fee_msat: max_fee.map(MsatString),
    }
}

fn estimate_wire(estimate: RoutingFeeEstimate) -> WireRoutingFeeEstimate {
    let limit_wire = |max_fee: MaxRoutingFee| MsatString(max_fee.0);
    match estimate {
        RoutingFeeEstimate::Estimated { fee, max_fee } => WireRoutingFeeEstimate::Estimated {
            fee_msat: MsatString(fee),
            max_fee_msat: limit_wire(max_fee),
        },
        RoutingFeeEstimate::NoSnapshot { max_fee } => WireRoutingFeeEstimate::NoSnapshot {
            max_fee_msat: limit_wire(max_fee),
        },
        RoutingFeeEstimate::NoUsableChannel { max_fee } => {
            WireRoutingFeeEstimate::NoUsableChannel {
                max_fee_msat: limit_wire(max_fee),
            }
        }
        RoutingFeeEstimate::RouteNotFound { limit, max_fee } => {
            WireRoutingFeeEstimate::RouteNotFound {
                limit_msat: limit.map(MsatString),
                max_fee_msat: limit_wire(max_fee),
            }
        }
    }
}

pub(super) fn path_of(payment_hash: PaymentHash) -> String {
    format!("/payments/{payment_hash}")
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
    let (sizing, max_fee) = named(&request).map_err(malformed)?;
    let payable = served.wallet.parse_invoice(request.bolt11).await?;
    let (amount, max_fee) = match sizing {
        Sizing::All => {
            let plan = served
                .wallet
                .prepare_bolt11_send_all(&payable, max_fee)
                .await?;
            (Some(plan.amount), Some(plan.max_fee))
        }
        Sizing::Named(amount) => (amount, max_fee),
    };
    let payment_hash = payable.invoice().payment_hash();
    let payment_amount = payable
        .invoice()
        .amount_milli_satoshis()
        .map(Msat)
        .or(amount);
    let status = match served.wallet.send(payable, amount, max_fee).await? {
        Attempt::Again => StatusCode::OK,
        Attempt::First => StatusCode::CREATED,
    };
    // Built from the request, not read back: the send may settle before a read, and a failed
    // read would answer an error for a send the node already has.
    let payment = Payment {
        payment_hash,
        amount: payment_amount,
        state: SendState::Pending,
    };
    Ok((
        status,
        [(LOCATION, path_of(payment_hash))],
        Json(payment_wire(payment)),
    ))
}

#[utoipa::path(
    post,
    path = "/payments/estimate-fee",
    request_body = NewPayment,
    responses(
        (status = OK, description = "What a dry run of the router found; nothing is sent", body = WireRoutingFeeEstimate),
        (status = BAD_REQUEST, body = ProblemDetails, content_type = "application/problem+json"),
        (status = CONFLICT, body = ProblemDetails, content_type = "application/problem+json"),
        (status = PAYLOAD_TOO_LARGE, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNSUPPORTED_MEDIA_TYPE, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNPROCESSABLE_ENTITY, body = ProblemDetails, content_type = "application/problem+json"),
        (status = INTERNAL_SERVER_ERROR, body = ProblemDetails, content_type = "application/problem+json"),
        (status = SERVICE_UNAVAILABLE, body = ProblemDetails, content_type = "application/problem+json"),
    )
)]
pub(super) async fn estimate_fee(
    State(served): State<Served>,
    Body(request): Body<NewPayment>,
) -> Result<Json<WireRoutingFeeEstimate>, Problem> {
    let (amount, max_fee) = named_amount(&request).map_err(malformed)?;
    let payable = served.wallet.parse_invoice(request.bolt11).await?;
    let estimate = served
        .wallet
        .estimate_routing_fee(&payable, amount, max_fee)
        .await?;
    Ok(Json(estimate_wire(estimate)))
}

#[utoipa::path(
    post,
    path = "/payments/preflight",
    request_body = NewPayment,
    responses(
        (status = OK, description = "The send would be accepted now; nothing is sent", body = PaymentPreflight),
        (status = BAD_REQUEST, body = ProblemDetails, content_type = "application/problem+json"),
        (status = CONFLICT, body = ProblemDetails, content_type = "application/problem+json"),
        (status = PAYLOAD_TOO_LARGE, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNSUPPORTED_MEDIA_TYPE, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNPROCESSABLE_ENTITY, body = ProblemDetails, content_type = "application/problem+json"),
        (status = INTERNAL_SERVER_ERROR, body = ProblemDetails, content_type = "application/problem+json"),
        (status = SERVICE_UNAVAILABLE, body = ProblemDetails, content_type = "application/problem+json"),
    )
)]
pub(super) async fn preflight(
    State(served): State<Served>,
    Body(request): Body<NewPayment>,
) -> Result<Json<PaymentPreflight>, Problem> {
    let (amount, max_fee) = named_amount(&request).map_err(malformed)?;
    let payable = served.wallet.parse_invoice(request.bolt11).await?;
    let preflight = served
        .wallet
        .preflight_send(&payable, amount, max_fee)
        .await?;
    Ok(Json(preflight_wire(payable.invoice(), preflight)))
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
    use std::str::FromStr;

    use super::*;

    fn invoice() -> Bolt11Invoice {
        use tender_ldk_engine::bitcoin::secp256k1::{Secp256k1, SecretKey};
        use tender_ldk_engine::lightning_invoice::{Currency, InvoiceBuilder};
        use tender_ldk_engine::lightning_types::payment::PaymentSecret;

        let key = SecretKey::from_slice(&[0x42; 32]).unwrap();
        InvoiceBuilder::new(Currency::Regtest)
            .description("rent\nMay".to_string())
            .payment_hash(PaymentHash([7; 32]))
            .payment_secret(PaymentSecret([8; 32]))
            .duration_since_epoch(std::time::Duration::from_secs(30))
            .expiry_time(std::time::Duration::from_secs(60))
            .min_final_cltv_expiry_delta(144)
            .build_signed(|digest| Secp256k1::new().sign_ecdsa_recoverable(digest, &key))
            .unwrap()
    }

    fn preflighted(attempt: Attempt, detail: PreflightDetail) -> PaymentPreflight {
        preflight_wire(&invoice(), SendPreflight { attempt, detail })
    }

    #[test]
    fn a_preflight_names_its_invoice_and_keeps_every_part_of_the_answer() {
        let sized = |headroom| PreflightDetail::Sized {
            amount: Msat(1_000),
            headroom,
            max_fee: MaxRoutingFee(Msat(50_010)),
        };
        let expected = PaymentPreflight {
            payment_hash: "07".repeat(32),
            description: "rent\nMay".to_string(),
            expires_at: Some("1970-01-01T00:01:30Z".to_string()),
            attempt: PreflightAttempt::Again,
            amount_msat: Some(MsatString(Msat(1_000))),
            limit_msat: Some(MsatString(Msat(5_000))),
            fit: Some(WirePreflightFit::OverWithFee),
            max_fee_msat: Some(MsatString(Msat(50_010))),
        };
        let headroom = tender_node::PreflightHeadroom {
            fit: PreflightFit::OverWithFee,
            limit: Msat(5_000),
        };
        assert_eq!(preflighted(Attempt::Again, sized(Some(headroom))), expected);
        assert_eq!(
            preflighted(Attempt::First, sized(None)),
            PaymentPreflight {
                attempt: PreflightAttempt::First,
                limit_msat: None,
                fit: None,
                ..expected.clone()
            }
        );
        assert_eq!(
            preflighted(
                Attempt::Again,
                PreflightDetail::Amountless {
                    limit: Some(Msat(5_000))
                }
            ),
            PaymentPreflight {
                amount_msat: None,
                fit: None,
                max_fee_msat: None,
                ..expected
            }
        );
    }

    #[test]
    fn every_routing_fee_estimate_keeps_its_fields_on_the_wire() {
        let max_fee = MaxRoutingFee(Msat(50_010));
        let wire = MsatString(Msat(50_010));
        for (estimate, expected) in [
            (
                RoutingFeeEstimate::Estimated {
                    fee: Msat(1_000),
                    max_fee,
                },
                WireRoutingFeeEstimate::Estimated {
                    fee_msat: MsatString(Msat(1_000)),
                    max_fee_msat: wire,
                },
            ),
            (
                RoutingFeeEstimate::NoSnapshot { max_fee },
                WireRoutingFeeEstimate::NoSnapshot { max_fee_msat: wire },
            ),
            (
                RoutingFeeEstimate::NoUsableChannel { max_fee },
                WireRoutingFeeEstimate::NoUsableChannel { max_fee_msat: wire },
            ),
            (
                RoutingFeeEstimate::RouteNotFound {
                    limit: Some(Msat(5_000)),
                    max_fee,
                },
                WireRoutingFeeEstimate::RouteNotFound {
                    limit_msat: Some(MsatString(Msat(5_000))),
                    max_fee_msat: wire,
                },
            ),
        ] {
            assert_eq!(estimate_wire(estimate), expected);
        }
    }

    #[test]
    fn a_request_names_its_amount_and_fee_limit_or_neither() {
        let request = |amount_msat, max_routing_fee_msat, all| NewPayment {
            bolt11: String::new(),
            amount_msat,
            max_routing_fee_msat,
            all,
        };
        let msat = |amount| Some(MsatString(Msat(amount)));
        assert_eq!(
            named(&request(None, None, false)),
            Ok((Sizing::Named(None), None))
        );
        assert_eq!(
            named(&request(msat(1_000), msat(2), false)),
            Ok((
                Sizing::Named(Some(Msat(1_000))),
                Some(MaxRoutingFee(Msat(2)))
            ))
        );
        assert_eq!(
            named(&request(None, msat(2), true)),
            Ok((Sizing::All, Some(MaxRoutingFee(Msat(2)))))
        );
        assert_eq!(
            named(&request(msat(1_000), None, true)),
            Err(NotSizing::AllWithAmount)
        );
        assert_eq!(
            named_amount(&request(None, None, true)),
            Err(NotSizing::AllWithoutSend)
        );
    }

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
        let reason = tender_node::Reason::from_str("route_not_found").unwrap();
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
}
