//! Spec 01, The API: `/invoices`, the invoices the wallet makes and what each is now.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::HeaderName;
use axum::http::StatusCode;
use axum::http::header::LOCATION;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use wallet_core::amount::{Msat, Ppm};
use wallet_core::fee_limit::LiquidityFeeLimits;
use wallet_core::invoice::{DEFAULT_EXPIRY_SECS, InvoiceState};
use wallet_core::time::rfc3339;
use wallet_node::{Invoice, PaymentHash};

use super::Served;
use super::amount::MsatString;
use super::body::Body;
use super::events::Failure;
use super::problem::{Field, Problem, ProblemDetails, ProblemType, RequestField};

/// The liquidity-fee limits the daemon is configured with, for a request that leaves one out.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LiquidityDefaults {
    pub max_proportional: Option<Ppm>,
    pub max_total: Option<Msat>,
}

/// An invoice to make.
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct NewInvoice {
    amount_msat: MsatString,
    #[serde(default)]
    description: String,
    /// How long the invoice stays payable, in seconds; an hour if left out.
    #[serde(default = "default_expiry")]
    expiry_secs: u32,
    /// The most the LSP may charge for inbound liquidity, as parts per million of the amount.
    max_liquidity_fee_ppm: Option<u32>,
    /// The most the LSP may charge for inbound liquidity in all.
    max_liquidity_fee_msat: Option<MsatString>,
}

fn default_expiry() -> u32 {
    DEFAULT_EXPIRY_SECS
}

/// The limits for `request`, a limit it leaves out taken from `defaults`; else the one missing
/// from both.
fn limits(
    request: &NewInvoice,
    defaults: LiquidityDefaults,
) -> Result<LiquidityFeeLimits, RequestField> {
    Ok(LiquidityFeeLimits {
        max_proportional: request
            .max_liquidity_fee_ppm
            .map(Ppm)
            .or(defaults.max_proportional)
            .ok_or(RequestField::LiquidityFeePpm)?,
        max_total: request
            .max_liquidity_fee_msat
            .as_ref()
            .map(|total| total.0)
            .or(defaults.max_total)
            .ok_or(RequestField::LiquidityFeeMsat)?,
    })
}

/// Where an invoice is in its life: open, then paid or expired.
#[derive(Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[schema(as = InvoiceState)]
enum Status {
    Expired,
    Open,
    Paid,
}

/// An invoice the wallet made.
#[derive(Serialize, ToSchema)]
#[schema(as = Invoice)]
pub struct InvoiceResource {
    /// The invoice's payment hash, as lowercase hex.
    payment_hash: String,
    bolt11: String,
    amount_msat: Option<MsatString>,
    description: String,
    /// When a payer's wallet stops paying it, as RFC 3339 in UTC.
    expires_at: Option<String>,
    state: Status,
    /// What arrived, once it is paid.
    #[serde(skip_serializing_if = "Option::is_none")]
    received_msat: Option<MsatString>,
    /// What the LSP kept for the channel it opened, once it is paid.
    #[serde(skip_serializing_if = "Option::is_none")]
    withheld_msat: Option<MsatString>,
    /// While it is open, why its latest payment was failed back.
    #[serde(skip_serializing_if = "Option::is_none")]
    failure: Option<Failure>,
}

impl From<Invoice> for InvoiceResource {
    fn from(invoice: Invoice) -> Self {
        let description = invoice.description();
        let (bolt11, state, failure) = (invoice.bolt11(), invoice.state(), invoice.failure());
        let (state, paid) = match state {
            InvoiceState::Expired => (Status::Expired, None),
            InvoiceState::Open => (Status::Open, None),
            InvoiceState::Paid(paid) => (Status::Paid, Some(paid)),
        };
        Self {
            payment_hash: bolt11.payment_hash().to_string(),
            amount_msat: bolt11
                .amount_milli_satoshis()
                .map(|msat| MsatString(Msat(msat))),
            description,
            expires_at: bolt11.expires_at().map(rfc3339),
            bolt11: bolt11.to_string(),
            state,
            received_msat: paid.map(|paid| MsatString(paid.received)),
            withheld_msat: paid.map(|paid| MsatString(paid.withheld)),
            failure: failure.map(Failure::from),
        }
    }
}

/// The payment hash a path names, in lowercase hex.
pub(super) fn payment_hash(hex: &str) -> Option<PaymentHash> {
    let digit = |byte: u8| match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    };
    let bytes: Vec<u8> = hex
        .as_bytes()
        .chunks(2)
        .map(|pair| match pair {
            [high, low] => Some(digit(*high)? << 4 | digit(*low)?),
            _ => None,
        })
        .collect::<Option<_>>()?;
    bytes.try_into().ok().map(PaymentHash)
}

pub(super) fn path_of(payment_hash: PaymentHash) -> String {
    format!("/invoices/{payment_hash}")
}

#[utoipa::path(
    post,
    path = "/invoices",
    request_body = NewInvoice,
    responses(
        (status = CREATED, body = InvoiceResource, headers(("Location" = String))),
        (status = BAD_REQUEST, body = ProblemDetails, content_type = "application/problem+json"),
        (status = PAYLOAD_TOO_LARGE, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNSUPPORTED_MEDIA_TYPE, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNPROCESSABLE_ENTITY, body = ProblemDetails, content_type = "application/problem+json"),
        (status = INTERNAL_SERVER_ERROR, body = ProblemDetails, content_type = "application/problem+json"),
        (status = SERVICE_UNAVAILABLE, body = ProblemDetails, content_type = "application/problem+json"),
    )
)]
pub async fn create(
    State(served): State<Served>,
    Body(request): Body<NewInvoice>,
) -> Result<(StatusCode, [(HeaderName, String); 1], Json<InvoiceResource>), Problem> {
    if request.amount_msat.0 == Msat(0) {
        return Err(Problem::of(ProblemType::ZeroAmount));
    }
    let limits = limits(&request, served.defaults.liquidity)
        .map_err(|limit| Problem::of(ProblemType::LimitMissing).with(Field::Limit(limit)))?;
    let bolt11 = served
        .wallet
        .receive(
            request.amount_msat.0,
            &limits,
            &request.description,
            request.expiry_secs,
        )
        .await?;
    let location = path_of(bolt11.payment_hash());
    let invoice = Invoice::new(bolt11, InvoiceState::Open, None);
    Ok((
        StatusCode::CREATED,
        [(LOCATION, location)],
        Json(invoice.into()),
    ))
}

#[utoipa::path(
    get,
    path = "/invoices/{payment_hash}",
    params(("payment_hash" = String, Path, description = "The invoice's payment hash, as lowercase hex")),
    responses(
        (status = OK, body = InvoiceResource),
        (status = NOT_FOUND, body = ProblemDetails, content_type = "application/problem+json"),
        (status = INTERNAL_SERVER_ERROR, body = ProblemDetails, content_type = "application/problem+json"),
        (status = SERVICE_UNAVAILABLE, body = ProblemDetails, content_type = "application/problem+json"),
    )
)]
pub async fn read(
    State(served): State<Served>,
    Path(hex): Path<String>,
) -> Result<Json<InvoiceResource>, Problem> {
    let not_found = || Problem::of(ProblemType::NotFound);
    let payment_hash = payment_hash(&hex).ok_or_else(not_found)?;
    let invoice = served
        .wallet
        .invoice(payment_hash)
        .await?
        .ok_or_else(not_found)?;
    Ok(Json(invoice.into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(json: &str) -> NewInvoice {
        serde_json::from_str(json).unwrap()
    }

    const DEFAULTS: LiquidityDefaults = LiquidityDefaults {
        max_proportional: Some(Ppm(5_000)),
        max_total: Some(Msat(2_000_000)),
    };

    #[test]
    fn a_limit_the_request_leaves_out_is_the_daemons() {
        let request = request(r#"{"amount_msat":"1000","max_liquidity_fee_ppm":100}"#);
        assert_eq!(
            limits(&request, DEFAULTS),
            Ok(LiquidityFeeLimits {
                max_proportional: Ppm(100),
                max_total: Msat(2_000_000),
            })
        );
    }

    #[test]
    fn a_limit_missing_from_both_refuses_the_request_naming_it() {
        let request = request(r#"{"amount_msat":"1000","max_liquidity_fee_ppm":100}"#);
        assert_eq!(
            limits(&request, LiquidityDefaults::default()),
            Err(RequestField::LiquidityFeeMsat)
        );
    }

    #[test]
    fn a_field_the_request_does_not_know_refuses_it() {
        assert!(
            serde_json::from_str::<NewInvoice>(r#"{"amount_msat":"1000","amount":"1"}"#).is_err()
        );
    }

    fn bolt11() -> wallet_node::Bolt11Invoice {
        use ldk_node::bitcoin::secp256k1::{Secp256k1, SecretKey};
        use ldk_node::lightning_invoice::{Currency, InvoiceBuilder};
        use ldk_node::lightning_types::payment::PaymentSecret;
        let secp = Secp256k1::new();
        let key = SecretKey::from_slice(&[0x42; 32]).unwrap();
        InvoiceBuilder::new(Currency::Regtest)
            .description("coffee".to_string())
            .payment_hash(PaymentHash([7; 32]))
            .payment_secret(PaymentSecret([8; 32]))
            .current_timestamp()
            .min_final_cltv_expiry_delta(144)
            .amount_milli_satoshis(50_000_000)
            .build_signed(|hash| secp.sign_ecdsa_recoverable(hash, &key))
            .unwrap()
    }

    #[test]
    fn an_invoice_names_what_arrived_only_once_it_is_paid() {
        let read = |state| {
            serde_json::to_value(InvoiceResource::from(Invoice::new(bolt11(), state, None)))
                .unwrap()
        };
        let open = read(InvoiceState::Open);
        assert_eq!(open["state"], "open");
        assert!(open.get("received_msat").is_none() && open.get("withheld_msat").is_none());
        let expired = read(InvoiceState::Expired);
        assert!(expired.get("received_msat").is_none());
        let paid = read(InvoiceState::Paid(wallet_node::Paid {
            received: Msat(49_000_000),
            withheld: Msat(1_000_000),
        }));
        assert_eq!(paid["state"], "paid");
        assert_eq!(paid["received_msat"], "49000000");
        assert_eq!(paid["withheld_msat"], "1000000");
    }

    #[test]
    fn a_path_names_a_payment_hash_in_lowercase_hex() {
        let hex = "07".repeat(32);
        assert_eq!(payment_hash(&hex), Some(PaymentHash([7; 32])));
        for refused in ["07", &"0G".repeat(32), &"AB".repeat(32), &"07".repeat(33)] {
            assert_eq!(payment_hash(refused), None, "{refused}");
        }
    }

    #[test]
    fn an_open_invoice_says_why_its_latest_payment_was_failed_back() {
        let overcharged = wallet_node::FailedBack::Overcharged {
            withheld: Msat(2_000_000),
            quoted: Msat(1_000_000),
        };
        let open = serde_json::to_value(InvoiceResource::from(Invoice::new(
            bolt11(),
            InvoiceState::Open,
            Some(overcharged),
        )))
        .unwrap();
        assert_eq!(
            open["failure"],
            serde_json::json!({
                "reason": "lsp_overcharged",
                "withheld_msat": "2000000",
                "quoted_msat": "1000000"
            })
        );
        let read = |state| {
            serde_json::to_value(InvoiceResource::from(Invoice::new(
                bolt11(),
                state,
                Some(overcharged),
            )))
            .unwrap()
        };
        assert!(read(InvoiceState::Expired).get("failure").is_none());
    }
}
