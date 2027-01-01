//! Spec 01, The API and spec 03, Sends on chain: `/onchain-payments`, sending to a Bitcoin
//! address under a client-chosen id and reading a send's current state.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::header::LOCATION;
use axum::http::{HeaderName, StatusCode};
use tender_api::hex::bytes32;
use tender_api::{
    BumpOnchainPayment, Fee, FeePriority, LeftOutCoins, MsatString, NewOnchainPayment,
    OnchainFeeEstimates, OnchainPayment as OnchainPaymentResource, OnchainPaymentPreflight,
    OnchainPaymentSource, OnchainPaymentState, OnchainPaymentTierPreflight, OnchainTierOutcome,
    OnchainTierQuote as OnchainTierQuoteResource, OnchainTierSource, PreflightOnchainPayment,
    PreflightOnchainTiers, ProblemDetails,
};
use tender_core::amount::{Msat, Sat};
use tender_core::error::ErrorKind;
use tender_core::fee_rate::SatPerKvb;
use tender_core::onchain_send::{
    Amount, ExactAmount, FeeSelection, NamedRate, NotExactAmount, SignedState,
};
use tender_node::bitcoin::Address;
use tender_node::bitcoin::address::NetworkUnchecked;
use tender_node::{
    Attempt, DuplicateSend, OnchainPayment, OnchainPreflight, OnchainSendId, OnchainSendReason,
    OnchainSendSource, OnchainSendState, OnchainTierPreflight, OnchainTierQuote, TierQuoteOutcome,
};

use super::Served;
use super::body::Body;
use super::events::onchain_send_failure_wire;
use super::problem::{HttpProblem, Problem, WalletProblem};

/// An on-chain payment id a path or body names, in lowercase hex.
pub(super) fn onchain_send_id(hex: &str) -> Option<OnchainSendId> {
    bytes32(hex).map(OnchainSendId)
}

pub(super) fn path_of(id: OnchainSendId) -> String {
    format!("/onchain-payments/{id}")
}

/// A validated request to send on chain, converted to domain types at the HTTP boundary.
struct ParsedRequest {
    id: OnchainSendId,
    send: ParsedSend,
}

/// What a send and its preflight both ask for.
struct ParsedSend {
    address: Address<NetworkUnchecked>,
    amount: Amount,
    duplicate: DuplicateSend,
    fee: FeeSelection,
}

/// The fields a send's body and its preflight's share.
struct SendFields<'a> {
    address: &'a str,
    all: bool,
    amount_msat: Option<MsatString>,
    below_estimate: bool,
    fee_priority: Option<FeePriority>,
    fee_rate_sat_per_kvb: Option<u64>,
    send_anyway: bool,
}

impl<'a> From<&'a NewOnchainPayment> for SendFields<'a> {
    fn from(request: &'a NewOnchainPayment) -> Self {
        Self {
            address: &request.address,
            all: request.all,
            amount_msat: request.amount_msat,
            below_estimate: request.below_estimate,
            fee_priority: request.fee_priority,
            fee_rate_sat_per_kvb: request.fee_rate_sat_per_kvb,
            send_anyway: request.send_anyway,
        }
    }
}

impl<'a> From<&'a PreflightOnchainPayment> for SendFields<'a> {
    fn from(request: &'a PreflightOnchainPayment) -> Self {
        Self {
            address: &request.address,
            all: request.all,
            amount_msat: request.amount_msat,
            below_estimate: request.below_estimate,
            fee_priority: request.fee_priority,
            fee_rate_sat_per_kvb: request.fee_rate_sat_per_kvb,
            send_anyway: request.send_anyway,
        }
    }
}

impl<'a> From<&'a PreflightOnchainTiers> for SendFields<'a> {
    fn from(request: &'a PreflightOnchainTiers) -> Self {
        Self {
            address: &request.address,
            all: request.all,
            amount_msat: request.amount_msat,
            below_estimate: false,
            fee_priority: None,
            fee_rate_sat_per_kvb: None,
            send_anyway: request.send_anyway,
        }
    }
}

#[derive(Debug, thiserror::Error)]
enum MalformedOnchainPayment {
    #[error("`all` and `amount_msat` cannot both be set")]
    AmountAndAll,
    #[error("either `amount_msat` or `all: true` must be set")]
    AmountOrAllMissing,
    #[error("`below_estimate` requires `fee_rate_sat_per_kvb`")]
    BelowEstimateWithoutRate,
    #[error("`fee_priority` and `fee_rate_sat_per_kvb` cannot both be set")]
    FeePriorityAndRate,
    #[error("`id` must be 64 lowercase hex characters")]
    InvalidId,
}

fn parse_request(request: &NewOnchainPayment) -> Result<ParsedRequest, Problem> {
    let id = onchain_send_id(&request.id).ok_or_else(|| {
        Problem::http_because(
            HttpProblem::MalformedBody,
            &MalformedOnchainPayment::InvalidId,
        )
    })?;
    let send = parse_send(&request.into())?;
    Ok(ParsedRequest { id, send })
}

fn parse_rate(sat_per_kvb: u64) -> Result<SatPerKvb, Problem> {
    SatPerKvb::new(sat_per_kvb)
        .map_err(|error| Problem::http_because(HttpProblem::FeeRateTooLow, &error))
}

fn parse_send(request: &SendFields<'_>) -> Result<ParsedSend, Problem> {
    let address = request
        .address
        .parse::<Address<NetworkUnchecked>>()
        .map_err(|source| Problem::http_because(HttpProblem::AddressUnparseable, &source))?;
    let amount = match (request.amount_msat, request.all) {
        (Some(_), true) => {
            return Err(Problem::http_because(
                HttpProblem::MalformedBody,
                &MalformedOnchainPayment::AmountAndAll,
            ));
        }
        (None, false) => {
            return Err(Problem::http_because(
                HttpProblem::MalformedBody,
                &MalformedOnchainPayment::AmountOrAllMissing,
            ));
        }
        (None, true) => Amount::All,
        (Some(amount), false) => match ExactAmount::try_from(amount.0) {
            Ok(exact) => Amount::Exact(exact),
            Err(error @ NotExactAmount::NotWholeSats(_)) => {
                return Err(Problem::wallet(
                    WalletProblem::AmountNotWholeSatoshis,
                    ErrorKind::Rule,
                    &error,
                ));
            }
            Err(error @ NotExactAmount::Zero) => {
                return Err(Problem::wallet(
                    WalletProblem::ZeroAmount,
                    ErrorKind::Rule,
                    &error,
                ));
            }
        },
    };
    let fee = match (
        request.fee_priority,
        request.fee_rate_sat_per_kvb,
        request.below_estimate,
    ) {
        (Some(_), Some(_), _) => {
            return Err(Problem::http_because(
                HttpProblem::MalformedBody,
                &MalformedOnchainPayment::FeePriorityAndRate,
            ));
        }
        (_, None, true) => {
            return Err(Problem::http_because(
                HttpProblem::MalformedBody,
                &MalformedOnchainPayment::BelowEstimateWithoutRate,
            ));
        }
        (None, None, false) => FeeSelection::default(),
        (Some(priority), None, false) => FeeSelection::Priority(priority.into()),
        (None, Some(sat_per_kvb), below_estimate) => FeeSelection::Custom(NamedRate {
            rate: parse_rate(sat_per_kvb)?,
            below_estimate,
        }),
    };
    let duplicate = if request.send_anyway {
        DuplicateSend::Allow
    } else {
        DuplicateSend::Refuse
    };
    Ok(ParsedSend {
        address,
        amount,
        duplicate,
        fee,
    })
}

fn onchain_preflight_wire(preflight: &OnchainPreflight) -> OnchainPaymentPreflight {
    let msat = |sat| MsatString(Msat::from(sat));
    let (source, left_out) = match preflight.source {
        OnchainSendSource::Direct { left_out } => (
            OnchainPaymentSource::Direct,
            (left_out.locked, left_out.unconfirmed),
        ),
        OnchainSendSource::SpliceOut => (OnchainPaymentSource::SpliceOut, (Sat(0), Sat(0))),
    };
    OnchainPaymentPreflight {
        source,
        amount_msat: msat(preflight.amount),
        fee_msat: msat(preflight.fee),
        fee_rate_sat_per_kvb: preflight.rate.sat_per_kvb().get(),
        estimate_sat_per_kvb: preflight.estimate.sat_per_kvb().get(),
        left_out: (left_out != (Sat(0), Sat(0))).then(|| LeftOutCoins {
            locked_msat: msat(left_out.0),
            unconfirmed_msat: msat(left_out.1),
        }),
    }
}

fn tier_quote_wire(quote: OnchainTierQuote) -> OnchainTierQuoteResource {
    OnchainTierQuoteResource {
        priority: quote.priority.into(),
        rate_sat_per_kvb: quote.rate.get(),
        over_limit: quote.over_limit,
        outcome: match quote.outcome {
            TierQuoteOutcome::Available { amount, fee } => OnchainTierOutcome::Available {
                amount_msat: MsatString(Msat::from(amount)),
                fee_msat: MsatString(Msat::from(fee)),
            },
            TierQuoteOutcome::Refused(refused) => OnchainTierOutcome::Refused {
                problem: Problem::from(OnchainSendReason::Refused(refused)).details(),
            },
        },
    }
}

fn tier_preflight_wire(preflight: &OnchainTierPreflight) -> OnchainPaymentTierPreflight {
    let msat = |sat| MsatString(Msat::from(sat));
    let source = match preflight.source {
        OnchainSendSource::Direct { left_out } => OnchainTierSource::Direct {
            left_out: ((left_out.locked, left_out.unconfirmed) != (Sat(0), Sat(0))).then(|| {
                LeftOutCoins {
                    locked_msat: msat(left_out.locked),
                    unconfirmed_msat: msat(left_out.unconfirmed),
                }
            }),
        },
        OnchainSendSource::SpliceOut => OnchainTierSource::SpliceOut,
    };
    OnchainPaymentTierPreflight {
        source,
        limit_sat_per_kvb: SatPerKvb::from(preflight.limit).get(),
        all_tiers_equal: preflight.all_tiers_equal,
        at_minimum: preflight.at_minimum,
        tiers: preflight.tiers.map(tier_quote_wire),
    }
}

fn onchain_payment_wire(payment: &OnchainPayment) -> OnchainPaymentResource {
    let amount_msat = match payment.amount {
        Amount::All => payment.built_amount.map(|sat| MsatString(Msat::from(sat))),
        Amount::Exact(exact) => Some(MsatString(Msat::from(exact.sat()))),
    };
    let base_rate = payment.rate.sat_per_kvb().get();
    let (fee_rate_sat_per_kvb, state, txid, fee_msat, confirmations, failure) = match payment.state
    {
        OnchainSendState::Failed(reason) => (
            base_rate,
            OnchainPaymentState::Failed,
            None,
            Fee::NotYet,
            None,
            Some(onchain_send_failure_wire(reason)),
        ),
        OnchainSendState::Negotiating => (
            base_rate,
            OnchainPaymentState::Negotiating,
            None,
            Fee::NotYet,
            None,
            None,
        ),
        OnchainSendState::Signed(signed) => {
            let (fee_rate, fee_msat) = match signed.version.cost {
                None => (base_rate, Fee::Unknown),
                Some(cost) => {
                    // Keep a user-named rate as given (spec 03, Fee rate); use the signed
                    // version's rate when a replacement bid a different one.
                    let fee_rate = if cost.rate == payment.rate.fee_rate() {
                        base_rate
                    } else {
                        cost.rate.sat_per_kvb().get()
                    };
                    (fee_rate, Fee::Known(MsatString(Msat::from(cost.fee))))
                }
            };
            let (state, confirmations) = match signed.state {
                SignedState::Confirmed { confirmations } => {
                    (OnchainPaymentState::Confirmed, confirmations.get())
                }
                SignedState::Confirming => (OnchainPaymentState::Confirming, 0),
                SignedState::Conflicted => (OnchainPaymentState::Conflicted, 0),
            };
            (
                fee_rate,
                state,
                Some(signed.version.txid.to_string()),
                fee_msat,
                Some(confirmations),
                None,
            )
        }
    };
    OnchainPaymentResource {
        id: payment.id.to_string(),
        address: payment.address.to_string(),
        amount_msat,
        fee_rate_sat_per_kvb,
        estimate_sat_per_kvb: payment.estimate.sat_per_kvb().get(),
        state,
        txid,
        fee_msat,
        confirmations,
        failure,
        bump_id: payment.bump_id.map(|id| id.to_string()),
    }
}

fn created(
    id: OnchainSendId,
    attempt: Attempt,
    payment: &OnchainPayment,
) -> (
    StatusCode,
    [(HeaderName, String); 1],
    Json<OnchainPaymentResource>,
) {
    let status = match attempt {
        Attempt::Again => StatusCode::OK,
        Attempt::First => StatusCode::CREATED,
    };
    (
        status,
        [(LOCATION, path_of(id))],
        Json(onchain_payment_wire(payment)),
    )
}

#[utoipa::path(
    post,
    path = "/onchain-payments",
    request_body = NewOnchainPayment,
    responses(
        (status = CREATED, description = "The first send on chain under this id", body = OnchainPaymentResource, headers(("Location" = String))),
        (status = OK, description = "A failed send on chain under this id, tried again", body = OnchainPaymentResource, headers(("Location" = String))),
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
    Body(request): Body<NewOnchainPayment>,
) -> Result<
    (
        StatusCode,
        [(HeaderName, String); 1],
        Json<OnchainPaymentResource>,
    ),
    Problem,
> {
    let ParsedRequest {
        id,
        send:
            ParsedSend {
                address,
                amount,
                duplicate,
                fee,
            },
    } = parse_request(&request)?;
    let (attempt, payment) = served
        .wallet
        .send_onchain(id, address, amount, fee, duplicate)
        .await?;
    Ok(created(id, attempt, &payment))
}

#[utoipa::path(
    post,
    path = "/onchain-payments/preflight",
    request_body = PreflightOnchainPayment,
    responses(
        (status = OK, description = "What the send would do now; nothing is sent", body = OnchainPaymentPreflight),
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
    Body(request): Body<PreflightOnchainPayment>,
) -> Result<Json<OnchainPaymentPreflight>, Problem> {
    let ParsedSend {
        address,
        amount,
        duplicate,
        fee,
    } = parse_send(&(&request).into())?;
    let preflight = served
        .wallet
        .preflight_onchain(address, amount, fee, duplicate)
        .await?;
    Ok(Json(onchain_preflight_wire(&preflight)))
}

fn parse_bump_request(request: BumpOnchainPayment) -> Result<SatPerKvb, Problem> {
    parse_rate(request.fee_rate_sat_per_kvb)
}

#[utoipa::path(
    post,
    path = "/onchain-payments/preflight-tiers",
    request_body = PreflightOnchainTiers,
    responses(
        (status = OK, description = "What the send would do now at each priority; nothing is sent", body = OnchainPaymentTierPreflight),
        (status = BAD_REQUEST, body = ProblemDetails, content_type = "application/problem+json"),
        (status = CONFLICT, body = ProblemDetails, content_type = "application/problem+json"),
        (status = PAYLOAD_TOO_LARGE, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNSUPPORTED_MEDIA_TYPE, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNPROCESSABLE_ENTITY, body = ProblemDetails, content_type = "application/problem+json"),
        (status = INTERNAL_SERVER_ERROR, body = ProblemDetails, content_type = "application/problem+json"),
        (status = SERVICE_UNAVAILABLE, body = ProblemDetails, content_type = "application/problem+json"),
    )
)]
pub(super) async fn preflight_tiers(
    State(served): State<Served>,
    Body(request): Body<PreflightOnchainTiers>,
) -> Result<Json<OnchainPaymentTierPreflight>, Problem> {
    let ParsedSend {
        address,
        amount,
        duplicate,
        fee: _,
    } = parse_send(&(&request).into())?;
    let preflight = served
        .wallet
        .preflight_onchain_tiers(address, amount, duplicate)
        .await?;
    Ok(Json(tier_preflight_wire(&preflight)))
}

#[utoipa::path(
    get,
    path = "/onchain-fee-estimates",
    responses(
        (status = OK, description = "The wallet's current estimate at each priority", body = OnchainFeeEstimates),
    )
)]
pub(super) async fn fee_estimates(State(served): State<Served>) -> Json<OnchainFeeEstimates> {
    let estimates = served.wallet.onchain_fee_estimates();
    Json(OnchainFeeEstimates {
        low_sat_per_kvb: estimates.low.get(),
        medium_sat_per_kvb: estimates.medium.get(),
        high_sat_per_kvb: estimates.high.get(),
        all_tiers_equal: estimates.all_equal(),
        at_minimum: estimates.at_minimum(),
    })
}

#[utoipa::path(
    post,
    path = "/onchain-payments/{id}/bump",
    params(("id" = String, Path, description = "The send's id, as 64 lowercase hex characters")),
    request_body = BumpOnchainPayment,
    responses(
        (status = OK, description = "The send after recording the bump (or the send refreshed against prior splice rounds while a splice bump negotiates)", body = OnchainPaymentResource),
        (status = BAD_REQUEST, body = ProblemDetails, content_type = "application/problem+json"),
        (status = NOT_FOUND, body = ProblemDetails, content_type = "application/problem+json"),
        (status = CONFLICT, body = ProblemDetails, content_type = "application/problem+json"),
        (status = PAYLOAD_TOO_LARGE, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNSUPPORTED_MEDIA_TYPE, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNPROCESSABLE_ENTITY, body = ProblemDetails, content_type = "application/problem+json"),
        (status = INTERNAL_SERVER_ERROR, body = ProblemDetails, content_type = "application/problem+json"),
        (status = SERVICE_UNAVAILABLE, body = ProblemDetails, content_type = "application/problem+json"),
    )
)]
pub(super) async fn bump(
    State(served): State<Served>,
    Path(hex): Path<String>,
    Body(request): Body<BumpOnchainPayment>,
) -> Result<Json<OnchainPaymentResource>, Problem> {
    let id = onchain_send_id(&hex).ok_or_else(|| Problem::http(HttpProblem::NotFound))?;
    let fee_rate = parse_bump_request(request)?;
    let payment = served.wallet.bump_onchain(id, fee_rate).await?;
    Ok(Json(onchain_payment_wire(&payment)))
}

#[utoipa::path(
    get,
    path = "/onchain-payments/{id}",
    params(("id" = String, Path, description = "The send's id, as 64 lowercase hex characters")),
    responses(
        (status = OK, body = OnchainPaymentResource),
        (status = NOT_FOUND, body = ProblemDetails, content_type = "application/problem+json"),
        (status = INTERNAL_SERVER_ERROR, body = ProblemDetails, content_type = "application/problem+json"),
        (status = SERVICE_UNAVAILABLE, body = ProblemDetails, content_type = "application/problem+json"),
    )
)]
pub(super) async fn read(
    State(served): State<Served>,
    Path(hex): Path<String>,
) -> Result<Json<OnchainPaymentResource>, Problem> {
    let not_found = || Problem::http(HttpProblem::NotFound);
    let id = onchain_send_id(&hex).ok_or_else(not_found)?;
    let payment = served
        .wallet
        .onchain_payment(id)
        .await?
        .ok_or_else(not_found)?;
    Ok(Json(onchain_payment_wire(&payment)))
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use axum::body::to_bytes;
    use axum::http::{Method, Request};
    use axum::response::IntoResponse as _;
    use tender_core::fee_rate::{FeeRate, ResolvedRate};
    use tender_core::onchain_send::{Cost, LeftOut, SignedSend, Version};
    use tender_node::bitcoin::Txid;
    use tender_node::bitcoin::hashes::Hash as _;
    use tender_node::{OnchainSendFailure, OnchainSendReason};
    use tower::ServiceExt as _;

    use super::*;
    use crate::api::test_router::with_router;

    const ADDRESS: &str = "bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080";

    fn valid_request() -> NewOnchainPayment {
        NewOnchainPayment {
            id: "ab".repeat(32),
            address: ADDRESS.to_string(),
            amount_msat: Some(MsatString(Msat(50_000_000))),
            all: false,
            fee_priority: None,
            fee_rate_sat_per_kvb: None,
            below_estimate: false,
            send_anyway: false,
        }
    }

    #[test]
    fn request_validation_refuses_bad_shape() {
        let cases = [
            (
                NewOnchainPayment {
                    id: "not-hex".to_string(),
                    ..valid_request()
                },
                "/problems/malformed-body",
            ),
            (
                NewOnchainPayment {
                    address: "not-an-address".to_string(),
                    ..valid_request()
                },
                "/problems/address-unparseable",
            ),
            (
                NewOnchainPayment {
                    all: true,
                    ..valid_request()
                },
                "/problems/malformed-body",
            ),
            (
                NewOnchainPayment {
                    amount_msat: None,
                    all: false,
                    ..valid_request()
                },
                "/problems/malformed-body",
            ),
            (
                NewOnchainPayment {
                    below_estimate: true,
                    ..valid_request()
                },
                "/problems/malformed-body",
            ),
            (
                NewOnchainPayment {
                    fee_priority: Some(FeePriority::Low),
                    below_estimate: true,
                    ..valid_request()
                },
                "/problems/malformed-body",
            ),
            (
                NewOnchainPayment {
                    fee_priority: Some(FeePriority::Low),
                    fee_rate_sat_per_kvb: Some(1_000),
                    ..valid_request()
                },
                "/problems/malformed-body",
            ),
        ];
        for (req, expected_kind) in cases {
            let details = parse_request(&req).err().unwrap().details();
            assert_eq!(details.status, 400);
            assert_eq!(details.kind, expected_kind);
        }
    }

    #[test]
    fn request_validation_refuses_invalid_amounts_and_rates_and_accepts_overrides() {
        let cases = [
            (
                NewOnchainPayment {
                    amount_msat: Some(MsatString(Msat(0))),
                    ..valid_request()
                },
                "/problems/zero-amount",
            ),
            (
                NewOnchainPayment {
                    amount_msat: Some(MsatString(Msat(1_500))),
                    ..valid_request()
                },
                "/problems/amount-not-whole-satoshis",
            ),
        ];
        for (req, expected_kind) in cases {
            let details = parse_request(&req).err().unwrap().details();
            assert_eq!(details.status, 422);
            assert_eq!(details.kind, expected_kind);
        }

        let too_low = parse_request(&NewOnchainPayment {
            fee_rate_sat_per_kvb: Some(99),
            ..valid_request()
        })
        .err()
        .unwrap()
        .details();
        assert_eq!(too_low.status, 400);
        assert_eq!(too_low.kind, "/problems/fee-rate-too-low");
        assert_eq!(
            too_low.detail,
            "fee rate must be at least 100 sat/kvB (0.1 sat/vB)"
        );

        for priority in [FeePriority::High, FeePriority::Low, FeePriority::Medium] {
            let parsed = parse_request(&NewOnchainPayment {
                fee_priority: Some(priority),
                ..valid_request()
            })
            .ok()
            .unwrap();
            assert_eq!(parsed.send.fee, FeeSelection::Priority(priority.into()));
        }

        let parsed = parse_request(&NewOnchainPayment {
            fee_rate_sat_per_kvb: Some(100),
            below_estimate: true,
            send_anyway: true,
            ..valid_request()
        })
        .ok()
        .unwrap();
        assert_eq!(parsed.send.duplicate, DuplicateSend::Allow);
        assert_eq!(
            parsed.send.fee,
            FeeSelection::Custom(NamedRate {
                rate: SatPerKvb::MIN,
                below_estimate: true,
            })
        );
        let all_parsed = parse_request(&NewOnchainPayment {
            amount_msat: None,
            all: true,
            ..valid_request()
        })
        .ok()
        .unwrap();
        assert_eq!(all_parsed.send.amount, Amount::All);
    }

    fn payment(rate: ResolvedRate, state: OnchainSendState) -> serde_json::Value {
        serde_json::to_value(onchain_payment_wire(&OnchainPayment {
            id: OnchainSendId([0xab; 32]),
            address: ADDRESS
                .parse::<Address<NetworkUnchecked>>()
                .unwrap()
                .assume_checked(),
            amount: Amount::Exact(ExactAmount::try_from(Msat(50_000_000)).unwrap()),
            built_amount: Some(Sat(50_000)),
            estimate: FeeRate::from_sat_per_kwu(500),
            rate,
            state,
            bump_id: None,
        }))
        .unwrap()
    }

    #[test]
    fn onchain_payment_wire_maps_every_state_and_fee_rate_rule() {
        let txid = Txid::from_byte_array([0xcd; 32]);
        let named_one = ResolvedRate::Named(SatPerKvb::new(1_000).unwrap());

        let negotiating = payment(named_one, OnchainSendState::Negotiating);
        assert_eq!(negotiating["state"], "negotiating");
        assert_eq!(negotiating["fee_rate_sat_per_kvb"], 1_000);
        assert_eq!(negotiating["estimate_sat_per_kvb"], 2_000);
        assert!(negotiating.get("txid").is_none());
        assert!(negotiating.get("fee_msat").is_none());
        assert!(negotiating.get("confirmations").is_none());
        assert!(negotiating.get("failure").is_none());

        let confirming = payment(
            named_one,
            OnchainSendState::Signed(SignedSend {
                state: SignedState::Confirming,
                version: Version {
                    txid,
                    cost: Some(Cost {
                        fee: Sat(700),
                        rate: FeeRate::from_sat_per_kwu(250),
                    }),
                },
            }),
        );
        assert_eq!(confirming["state"], "confirming");
        assert_eq!(confirming["fee_rate_sat_per_kvb"], 1_000);
        assert_eq!(confirming["fee_msat"], "700000");
        assert_eq!(confirming["confirmations"], 0);
        assert_eq!(confirming["txid"], txid.to_string());

        let confirmed = payment(
            named_one,
            OnchainSendState::Signed(SignedSend {
                state: SignedState::Confirmed {
                    confirmations: NonZeroU32::new(3).unwrap(),
                },
                version: Version {
                    txid,
                    cost: Some(Cost {
                        fee: Sat(1_400),
                        rate: FeeRate::from_sat_per_kwu(1_000),
                    }),
                },
            }),
        );
        assert_eq!(confirmed["state"], "confirmed");
        assert_eq!(confirmed["fee_rate_sat_per_kvb"], 4_000);
        assert_eq!(confirmed["fee_msat"], "1400000");
        assert_eq!(confirmed["confirmations"], 3);

        let conflicted = payment(
            named_one,
            OnchainSendState::Signed(SignedSend {
                state: SignedState::Conflicted,
                version: Version { txid, cost: None },
            }),
        );
        assert_eq!(conflicted["state"], "conflicted");
        assert_eq!(conflicted.get("fee_msat"), Some(&serde_json::Value::Null));
        assert_eq!(conflicted["confirmations"], 0);

        let failed = payment(
            named_one,
            OnchainSendState::Failed(OnchainSendFailure::PeerDisconnected),
        );
        assert_eq!(failed["state"], "failed");
        assert_eq!(
            failed["failure"],
            serde_json::json!({"reason": "peer_disconnected"})
        );
        assert!(failed.get("txid").is_none());
    }

    #[test]
    fn created_response_sets_status_and_location_from_attempt() {
        let id = OnchainSendId([0xab; 32]);
        let domain = OnchainPayment {
            id,
            address: ADDRESS
                .parse::<Address<NetworkUnchecked>>()
                .unwrap()
                .assume_checked(),
            amount: Amount::Exact(ExactAmount::try_from(Msat(50_000_000)).unwrap()),
            built_amount: Some(Sat(50_000)),
            estimate: FeeRate::from_sat_per_kwu(500),
            rate: ResolvedRate::Estimate(FeeRate::from_sat_per_kwu(500)),
            state: OnchainSendState::Negotiating,
            bump_id: None,
        };
        let (first_status, first_headers, _) = created(id, Attempt::First, &domain);
        assert_eq!(first_status, StatusCode::CREATED);
        assert_eq!(
            first_headers,
            [(LOCATION, format!("/onchain-payments/{id}"))]
        );

        let (again_status, again_headers, _) = created(id, Attempt::Again, &domain);
        assert_eq!(again_status, StatusCode::OK);
        assert_eq!(
            again_headers,
            [(LOCATION, format!("/onchain-payments/{id}"))]
        );
    }

    #[test]
    fn onchain_payment_wire_maps_all_amount_from_built_amount() {
        let payment = |built_amount| {
            serde_json::to_value(onchain_payment_wire(&OnchainPayment {
                id: OnchainSendId([0xab; 32]),
                address: ADDRESS
                    .parse::<Address<NetworkUnchecked>>()
                    .unwrap()
                    .assume_checked(),
                amount: Amount::All,
                built_amount,
                estimate: FeeRate::from_sat_per_kwu(500),
                rate: ResolvedRate::Estimate(FeeRate::from_sat_per_kwu(500)),
                state: OnchainSendState::Negotiating,
                bump_id: None,
            }))
            .unwrap()
        };
        let unbuilt = payment(None);
        assert_eq!(unbuilt.get("amount_msat"), Some(&serde_json::Value::Null));

        let built = payment(Some(Sat(48_500)));
        assert_eq!(built["amount_msat"], "48500000");
    }

    #[test]
    fn onchain_preflight_wire_names_coins_left_out_only_where_there_are_any() {
        let preflight = |source| {
            serde_json::to_value(onchain_preflight_wire(&OnchainPreflight {
                amount: Sat(50_000),
                estimate: FeeRate::from_sat_per_kwu(501),
                fee: Sat(321),
                rate: ResolvedRate::Named(SatPerKvb::new(5_000).unwrap()),
                source,
            }))
            .unwrap()
        };
        let direct = |locked, unconfirmed| {
            preflight(OnchainSendSource::Direct {
                left_out: LeftOut {
                    locked: Sat(locked),
                    unconfirmed: Sat(unconfirmed),
                },
            })
        };
        let splice_out = serde_json::json!({
            "source": "splice_out",
            "amount_msat": "50000000",
            "fee_msat": "321000",
            "fee_rate_sat_per_kvb": 5000,
            "estimate_sat_per_kvb": 2004,
        });
        assert_eq!(preflight(OnchainSendSource::SpliceOut), splice_out);
        let mut nothing_left_out = splice_out;
        nothing_left_out["source"] = "direct".into();
        assert_eq!(direct(0, 0), nothing_left_out);
        assert_eq!(
            direct(7, 0)["left_out"],
            serde_json::json!({"locked_msat": "7000", "unconfirmed_msat": "0"})
        );
        assert_eq!(
            direct(0, 9)["left_out"],
            serde_json::json!({"locked_msat": "0", "unconfirmed_msat": "9000"})
        );
    }

    #[test]
    fn a_preflight_of_a_duplicate_is_a_conflict_pointing_at_the_earlier_send() {
        let existing = OnchainSendId([0xbb; 32]);
        let reason = || OnchainSendReason::DuplicateInFlight {
            existing: Box::new(OnchainPayment {
                id: existing,
                address: ADDRESS
                    .parse::<Address<NetworkUnchecked>>()
                    .unwrap()
                    .assume_checked(),
                amount: Amount::All,
                built_amount: None,
                estimate: FeeRate::from_sat_per_kwu(500),
                rate: ResolvedRate::Estimate(FeeRate::from_sat_per_kwu(500)),
                state: OnchainSendState::Negotiating,
                bump_id: None,
            }),
        };
        let details = Problem::from(reason()).details();
        assert_eq!(details.status, 409);
        assert_eq!(details.kind, "/problems/onchain-payment-duplicate");
        assert_eq!(details.fields["existing_id"], existing.to_string());
        let response = Problem::from(reason()).into_response();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(response.headers()[LOCATION], path_of(existing));
    }

    #[test]
    fn the_served_preflight_refuses_what_it_cannot_send_and_is_no_sends_id() {
        with_router("preflight", async |app| {
            let call = async |method: Method, uri: &str, body: serde_json::Value| {
                let request = Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(body.to_string()))
                    .unwrap();
                let response = app.clone().oneshot(request).await.unwrap();
                let status = response.status().as_u16();
                let allow = response.headers().get("allow").cloned();
                let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
                let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                (status, body["type"].as_str().unwrap().to_owned(), allow)
            };
            let preflight = async |body| {
                let (status, kind, _) =
                    call(Method::POST, "/onchain-payments/preflight", body).await;
                (status, kind)
            };
            let is = |status, kind: &str| (status, kind.to_owned());

            assert_eq!(
                preflight(serde_json::json!({"address": ADDRESS, "amount_msat": "50000000"})).await,
                is(422, "/problems/amount-over-maximum")
            );
            assert_eq!(
                preflight(serde_json::json!({"address": ADDRESS, "all": true})).await,
                is(422, "/problems/nothing-to-send")
            );
            let testnet = "tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx";
            assert_eq!(
                preflight(serde_json::json!({"address": testnet, "all": true})).await,
                is(422, "/problems/other-network")
            );
            let tiers = async |body| {
                let (status, kind, _) =
                    call(Method::POST, "/onchain-payments/preflight-tiers", body).await;
                (status, kind)
            };
            assert_eq!(
                tiers(serde_json::json!({"address": testnet, "all": true})).await,
                is(422, "/problems/other-network")
            );
            assert_eq!(
                tiers(serde_json::json!({"address": ADDRESS, "all": true, "fee_priority": "low"}))
                    .await,
                is(400, "/problems/malformed-body")
            );
            for body in [
                serde_json::json!({"address": ADDRESS}),
                serde_json::json!({"address": ADDRESS, "all": true, "id": "ab".repeat(32)}),
            ] {
                assert_eq!(preflight(body).await, is(400, "/problems/malformed-body"));
            }

            let (status, _, allow) = call(
                Method::GET,
                "/onchain-payments/preflight",
                serde_json::Value::Null,
            )
            .await;
            assert_eq!((status, allow.unwrap().to_str().unwrap()), (405, "POST"));
            let (status, kind, _) = call(
                Method::GET,
                &path_of(OnchainSendId([0xab; 32])),
                serde_json::Value::Null,
            )
            .await;
            assert_eq!((status, kind), is(404, "/problems/not-found"));
        });
    }

    #[test]
    fn a_tier_preflight_carries_each_quote_and_the_problem_of_a_refused_one() {
        use tender_core::fee_rate::FeePriority as Priority;

        let quote = |priority, outcome| OnchainTierQuote {
            priority,
            rate: SatPerKvb::new(20_000).unwrap(),
            over_limit: true,
            outcome,
        };
        let available = TierQuoteOutcome::Available {
            amount: Sat(50_000),
            fee: Sat(321),
        };
        let refused = TierQuoteOutcome::Refused(tender_core::onchain_send::Refused::BelowDust {
            amount: Sat(100),
            limit: Sat(294),
        });
        let wire = serde_json::to_value(tier_preflight_wire(&OnchainTierPreflight {
            all_tiers_equal: true,
            at_minimum: false,
            limit: tender_node::MaxOnchainSendFeeRate::default(),
            source: OnchainSendSource::Direct {
                left_out: LeftOut {
                    locked: Sat(7),
                    unconfirmed: Sat(0),
                },
            },
            tiers: [
                quote(Priority::Low, available),
                quote(Priority::Medium, available),
                quote(Priority::High, refused),
            ],
        }))
        .unwrap();
        assert_eq!(wire["source"], "direct");
        assert_eq!(wire["left_out"]["locked_msat"], "7000");
        assert_eq!(wire["limit_sat_per_kvb"], 15_000);
        assert_eq!(
            wire["tiers"][0],
            serde_json::json!({"priority": "low", "rate_sat_per_kvb": 20000, "over_limit": true,
                "outcome": {"kind": "available", "amount_msat": "50000000", "fee_msat": "321000"}})
        );
        assert_eq!(
            wire["tiers"][2]["outcome"]["problem"]["type"],
            "/problems/amount-below-dust"
        );
        assert_eq!(
            wire["tiers"][2]["outcome"]["problem"]["limit_msat"],
            "294000"
        );
    }

    #[test]
    fn bump_request_validation_refuses_under_100_sat_per_kvb() {
        let details = parse_bump_request(BumpOnchainPayment {
            fee_rate_sat_per_kvb: 99,
        })
        .err()
        .unwrap()
        .details();
        assert_eq!(details.status, 400);
        assert_eq!(details.kind, "/problems/fee-rate-too-low");

        for rate in [100, 25_000] {
            assert_eq!(
                parse_bump_request(BumpOnchainPayment {
                    fee_rate_sat_per_kvb: rate,
                })
                .ok(),
                Some(SatPerKvb::new(rate).unwrap())
            );
        }
    }
}
