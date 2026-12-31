//! Spec 01, The API: `/lnurl-invoices`, an invoice from an LNURL-pay service, checked and not
//! paid.

use axum::Json;
use axum::extract::State;
use tender_api::{LnurlInvoice, MsatString, NewLnurlInvoice, ProblemDetails};
use tender_core::amount::Msat;
use tender_core::fee_limit::MaxRoutingFee;
use tender_node::{LnurlTarget, LnurlTargetError, PreparedLightningSend};

use super::Served;
use super::body::Body;
use super::problem::{HttpProblem, Problem, WalletProblem};

/// How much the invoice is to ask for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Sizing {
    All,
    Exact(Msat),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("give one of `amount_msat` and `all: true`")]
struct OneAmount;

fn sizing(amount: Option<MsatString>, all: bool) -> Result<Sizing, OneAmount> {
    match (amount, all) {
        (Some(amount), false) => Ok(Sizing::Exact(amount.0)),
        (None, true) => Ok(Sizing::All),
        (Some(_), true) | (None, false) => Err(OneAmount),
    }
}

fn target(text: &str) -> Result<LnurlTarget, Problem> {
    text.trim().parse().map_err(|error| match error {
        LnurlTargetError::Bip353Unsupported => Problem::wallet(
            WalletProblem::LnurlBip353,
            tender_node::ErrorKind::Rule,
            &error,
        ),
        error => Problem::http_because(HttpProblem::TargetUnparseable, &error),
    })
}

fn invoice_wire(prepared: PreparedLightningSend) -> LnurlInvoice {
    LnurlInvoice {
        invoice: prepared.payable.input().to_string(),
        payment_hash: prepared.payable.invoice().payment_hash().to_string(),
        amount_msat: MsatString(prepared.amount),
        max_routing_fee_msat: MsatString(prepared.max_fee.0),
        clamped: prepared.clamped,
        description: prepared.description,
    }
}

#[utoipa::path(
    post,
    path = "/lnurl-invoices",
    request_body = NewLnurlInvoice,
    responses(
        (status = OK, description = "A checked invoice; nothing is sent", body = LnurlInvoice),
        (status = BAD_REQUEST, body = ProblemDetails, content_type = "application/problem+json"),
        (status = PAYLOAD_TOO_LARGE, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNSUPPORTED_MEDIA_TYPE, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNPROCESSABLE_ENTITY, body = ProblemDetails, content_type = "application/problem+json"),
        (status = INTERNAL_SERVER_ERROR, body = ProblemDetails, content_type = "application/problem+json"),
        (status = SERVICE_UNAVAILABLE, body = ProblemDetails, content_type = "application/problem+json"),
    )
)]
pub(super) async fn create(
    State(served): State<Served>,
    Body(request): Body<NewLnurlInvoice>,
) -> Result<Json<LnurlInvoice>, Problem> {
    let sizing = sizing(request.amount_msat, request.all)
        .map_err(|error| Problem::http_because(HttpProblem::MalformedBody, &error))?;
    let target = target(&request.target)?;
    let max_fee = request.max_routing_fee_msat.map(|fee| MaxRoutingFee(fee.0));
    let prepared = match sizing {
        Sizing::All => {
            served
                .wallet
                .prepare_lnurl_send_all(&target, max_fee)
                .await?
        }
        Sizing::Exact(amount) => {
            let params = served.wallet.resolve_lnurl(&target).await?;
            served
                .wallet
                .prepare_lnurl_send(&params, amount, max_fee)
                .await?
        }
    };
    Ok(Json(invoice_wire(prepared)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exactly_one_of_an_amount_and_all_is_taken() {
        let amount = Some(MsatString(Msat(1_000)));
        assert_eq!(sizing(amount, false), Ok(Sizing::Exact(Msat(1_000))));
        assert_eq!(sizing(None, true), Ok(Sizing::All));
        assert_eq!(sizing(amount, true), Err(OneAmount));
        assert_eq!(sizing(None, false), Err(OneAmount));
    }

    #[test]
    fn a_target_is_refused_by_what_is_wrong_with_it() {
        let refused = |text| target(text).err().map(Problem::details);
        for (text, status, kind) in [
            (
                "\u{20bf}maria@example.com",
                422,
                "/problems/bip353-unsupported",
            ),
            ("not a target", 400, "/problems/target-unparseable"),
            ("lnurl1qqqq", 400, "/problems/target-unparseable"),
        ] {
            let details = refused(text).unwrap();
            assert_eq!(
                (details.status, details.kind.as_str()),
                (status, kind),
                "{text}"
            );
        }
        assert!(refused(" lightning:shop@pay.example ").is_none());
    }
}
