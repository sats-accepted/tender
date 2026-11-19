//! Spec 01, The API: an error as RFC 9457 Problem Details.

use std::error::Error;

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::http::StatusCode;
use axum::http::header::CONTENT_TYPE;
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use serde_json::{Map, Value};
use utoipa::ToSchema;
use wallet_core::amount::Msat;
use wallet_core::fee_limit::Limit;
use wallet_core::report::chain;
use wallet_node::{BalanceError, InvoiceError, NodeError, ReceiveError};

/// Each failure mode the API answers, with its status and wording.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProblemType {
    BodyNotJson,
    BodyTooLarge,
    ChainSyncFailed,
    ChannelUnusable,
    ClockBeforeEpoch,
    DescriptionTooLong,
    InvoiceFailed,
    InvoiceUnreadable,
    InvoiceUnrecorded,
    LimitMissing,
    LiquidityFeeOverLimit,
    LiquidityRequestFailed,
    LspUnavailable,
    MalformedBody,
    MethodNotAllowed,
    NotFound,
    PaymentsUnreadable,
    Stopping,
    ZeroAmount,
}

impl ProblemType {
    fn status(self) -> StatusCode {
        match self {
            Self::BodyNotJson => StatusCode::UNSUPPORTED_MEDIA_TYPE,
            Self::BodyTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Self::ChainSyncFailed
            | Self::ChannelUnusable
            | Self::LiquidityRequestFailed
            | Self::LspUnavailable
            | Self::Stopping => StatusCode::SERVICE_UNAVAILABLE,
            Self::ClockBeforeEpoch
            | Self::InvoiceFailed
            | Self::InvoiceUnreadable
            | Self::InvoiceUnrecorded
            | Self::PaymentsUnreadable => StatusCode::INTERNAL_SERVER_ERROR,
            Self::DescriptionTooLong
            | Self::LimitMissing
            | Self::LiquidityFeeOverLimit
            | Self::ZeroAmount => StatusCode::UNPROCESSABLE_ENTITY,
            Self::MalformedBody => StatusCode::BAD_REQUEST,
            Self::MethodNotAllowed => StatusCode::METHOD_NOT_ALLOWED,
            Self::NotFound => StatusCode::NOT_FOUND,
        }
    }

    fn slug(self) -> &'static str {
        match self {
            Self::BodyNotJson => "body-not-json",
            Self::BodyTooLarge => "body-too-large",
            Self::ChainSyncFailed => "chain-sync-failed",
            Self::ChannelUnusable => "channel-unusable",
            Self::ClockBeforeEpoch => "clock-before-epoch",
            Self::DescriptionTooLong => "description-too-long",
            Self::InvoiceFailed => "invoice-failed",
            Self::InvoiceUnreadable => "invoice-unreadable",
            Self::InvoiceUnrecorded => "invoice-unrecorded",
            Self::LimitMissing => "limit-missing",
            Self::LiquidityFeeOverLimit => "liquidity-fee-over-limit",
            Self::LiquidityRequestFailed => "liquidity-request-failed",
            Self::LspUnavailable => "lsp-unavailable",
            Self::MalformedBody => "malformed-body",
            Self::MethodNotAllowed => "method-not-allowed",
            Self::NotFound => "not-found",
            Self::PaymentsUnreadable => "payments-unreadable",
            Self::Stopping => "stopping",
            Self::ZeroAmount => "zero-amount",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::BodyNotJson => "The body is not JSON",
            Self::BodyTooLarge => "The body is too large",
            Self::ChainSyncFailed => "Syncing with the chain failed",
            Self::ChannelUnusable => "The channel with the LSP is not usable",
            Self::ClockBeforeEpoch => "The clock is before the Unix epoch",
            Self::DescriptionTooLong => "The description does not fit in an invoice",
            Self::InvoiceFailed => "Making the invoice failed",
            Self::InvoiceUnreadable => "The invoice's record cannot be read",
            Self::InvoiceUnrecorded => "The invoice was made but not recorded",
            Self::LimitMissing => "A fee limit is missing",
            Self::LiquidityFeeOverLimit => "The LSP's fee is over the limit",
            Self::LiquidityRequestFailed => "Buying liquidity from the LSP failed",
            Self::LspUnavailable => "The LSP is not reachable",
            Self::MalformedBody => "The body does not fit the request",
            Self::MethodNotAllowed => "Method not allowed",
            Self::NotFound => "No such resource",
            Self::PaymentsUnreadable => "The node's payments cannot be read",
            Self::Stopping => "The wallet is stopping",
            Self::ZeroAmount => "The amount is zero",
        }
    }

    fn detail(self) -> &'static str {
        match self {
            Self::BodyNotJson => "Send the body as JSON, with Content-Type: application/json.",
            Self::BodyTooLarge => "Send a smaller body.",
            Self::ChainSyncFailed => {
                "The wallet could not sync with its chain source; ask again once it answers."
            }
            Self::ChannelUnusable => {
                "The channel with the LSP did not come back in time; ask again once it has."
            }
            Self::ClockBeforeEpoch => "Set the system clock right.",
            Self::DescriptionTooLong => "Shorten the description.",
            Self::InvoiceFailed => "The node could not make the invoice; its causes say why.",
            Self::InvoiceUnreadable => {
                "The wallet's record of this invoice could not be read; its causes say why."
            }
            Self::InvoiceUnrecorded => {
                "The node made the invoice but the wallet could not record it, so it is not \
                 returned; its causes say why."
            }
            Self::LimitMissing => {
                "Give the limit `limit` names in the request, or configure the daemon with it."
            }
            Self::LiquidityFeeOverLimit => {
                "The LSP asks more than `limit_msat`, the cap the limits in `set_by` put on it; \
                 raise them or receive less."
            }
            Self::LiquidityRequestFailed => {
                "The LSP did not answer, or offered nothing for this amount; ask again, or try \
                 another amount."
            }
            Self::LspUnavailable => "The wallet cannot reach the LSP; ask again once it can.",
            Self::MalformedBody => "Fix the body as its causes say; /openapi.json describes it.",
            Self::MethodNotAllowed => {
                "This resource takes only the methods its Allow header lists."
            }
            Self::NotFound => "Nothing is at this path; /openapi.json lists the paths there are.",
            Self::PaymentsUnreadable => {
                "The node's payment store could not be read; its causes say why."
            }
            Self::Stopping => "The wallet is stopping; ask again once it has started.",
            Self::ZeroAmount => "Ask for an amount above zero.",
        }
    }
}

/// A field of a request that a problem names.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RequestField {
    MaxLiquidityFeeMsat,
    MaxLiquidityFeePpm,
}

impl RequestField {
    pub fn name(self) -> &'static str {
        match self {
            Self::MaxLiquidityFeeMsat => "max_liquidity_fee_msat",
            Self::MaxLiquidityFeePpm => "max_liquidity_fee_ppm",
        }
    }
}

/// A problem's own structured field, named apart from every standard member.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Field {
    /// The request field a missing limit belongs in.
    Limit(RequestField),
    /// A fee limit, in millisatoshis.
    LimitMsat(Msat),
    /// The limits that set `limit_msat`.
    SetBy(Vec<RequestField>),
}

impl Field {
    fn entry(&self) -> (String, Value) {
        let (name, value) = match self {
            Self::Limit(field) => ("limit", field.name().into()),
            Self::LimitMsat(msat) => ("limit_msat", msat.0.to_string().into()),
            Self::SetBy(fields) => (
                "set_by",
                fields
                    .iter()
                    .map(|field| Value::from(field.name()))
                    .collect(),
            ),
        };
        (name.to_string(), value)
    }
}

/// An error the API answers with: its type, its own fields, and the error with every cause it
/// carries.
pub struct Problem {
    kind: ProblemType,
    fields: Vec<Field>,
    causes: Vec<String>,
}

/// The Problem Details object an error is written as.
#[derive(Debug, Eq, PartialEq, Serialize, ToSchema)]
pub struct ProblemDetails {
    /// The problem's type: a path under `/problems/`.
    #[serde(rename = "type")]
    kind: String,
    title: &'static str,
    status: u16,
    /// What happened, and what would let the request through.
    detail: &'static str,
    /// The error with every cause it carries, outermost first.
    causes: Vec<String>,
    /// The problem's own fields, such as the limit that refused the request.
    #[serde(flatten)]
    fields: Map<String, Value>,
}

impl Problem {
    fn new(kind: ProblemType, error: Option<&(dyn Error + 'static)>) -> Self {
        Self {
            kind,
            fields: Vec::new(),
            causes: error.map(chain).unwrap_or_default(),
        }
    }

    pub fn of(kind: ProblemType) -> Self {
        Self::new(kind, None)
    }

    /// The problem with one more field of its own.
    pub fn with(mut self, field: Field) -> Self {
        self.fields.push(field);
        self
    }

    fn details(self) -> ProblemDetails {
        ProblemDetails {
            kind: format!("/problems/{}", self.kind.slug()),
            title: self.kind.title(),
            status: self.kind.status().as_u16(),
            detail: self.kind.detail(),
            causes: self.causes,
            fields: self.fields.iter().map(Field::entry).collect(),
        }
    }
}

impl IntoResponse for Problem {
    fn into_response(self) -> Response {
        let status = self.kind.status();
        (
            status,
            [(CONTENT_TYPE, "application/problem+json")],
            Json(self.details()),
        )
            .into_response()
    }
}

impl From<BalanceError> for Problem {
    fn from(error: BalanceError) -> Self {
        let kind = match &error {
            BalanceError::Shutdown(_) | BalanceError::Sync(NodeError::NotRunning) => {
                ProblemType::Stopping
            }
            BalanceError::Sync(_) => ProblemType::ChainSyncFailed,
        };
        Self::new(kind, Some(&error))
    }
}

impl From<InvoiceError> for Problem {
    fn from(error: InvoiceError) -> Self {
        let kind = match &error {
            InvoiceError::Clock { .. } => ProblemType::ClockBeforeEpoch,
            InvoiceError::Corrupt { .. }
            | InvoiceError::Mismatched { .. }
            | InvoiceError::Read { .. } => ProblemType::InvoiceUnreadable,
            InvoiceError::Payments {
                source: NodeError::NotRunning,
                ..
            }
            | InvoiceError::Shutdown { .. } => ProblemType::Stopping,
            InvoiceError::Payments { .. } | InvoiceError::Unrecorded { .. } => {
                ProblemType::PaymentsUnreadable
            }
        };
        Self::new(kind, Some(&error))
    }
}

/// The request fields whose limit set an opening-fee cap.
fn set_by(limit: Limit) -> Vec<RequestField> {
    match limit {
        Limit::Both => vec![
            RequestField::MaxLiquidityFeeMsat,
            RequestField::MaxLiquidityFeePpm,
        ],
        Limit::Rate => vec![RequestField::MaxLiquidityFeePpm],
        Limit::Total => vec![RequestField::MaxLiquidityFeeMsat],
    }
}

impl From<ReceiveError> for Problem {
    fn from(error: ReceiveError) -> Self {
        let problem = |kind| Self::new(kind, Some(&error));
        match &error {
            ReceiveError::ChannelInvoice {
                source: NodeError::NotRunning,
                ..
            }
            | ReceiveError::Invoice {
                source: NodeError::NotRunning,
                ..
            }
            | ReceiveError::Shutdown { .. } => problem(ProblemType::Stopping),
            ReceiveError::ChannelInvoice { .. } | ReceiveError::Invoice { .. } => {
                problem(ProblemType::InvoiceFailed)
            }
            ReceiveError::Description { .. } => problem(ProblemType::DescriptionTooLong),
            ReceiveError::FeeOverCap { cap, .. } => problem(ProblemType::LiquidityFeeOverLimit)
                .with(Field::LimitMsat(cap.fee()))
                .with(Field::SetBy(set_by(cap.limit()))),
            // LDK Node also answers a request that timed out with `LiquidityRequestFailed`.
            ReceiveError::Liquidity {
                source: NodeError::LiquiditySourceUnavailable,
                ..
            } => problem(ProblemType::LspUnavailable),
            ReceiveError::Liquidity { .. } => problem(ProblemType::LiquidityRequestFailed),
            ReceiveError::Record { .. } => problem(ProblemType::InvoiceUnrecorded),
            ReceiveError::Unusable { .. } => problem(ProblemType::ChannelUnusable),
        }
    }
}

impl From<JsonRejection> for Problem {
    fn from(rejection: JsonRejection) -> Self {
        let kind = match &rejection {
            JsonRejection::MissingJsonContentType(_) => ProblemType::BodyNotJson,
            rejection if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE => {
                ProblemType::BodyTooLarge
            }
            _ => ProblemType::MalformedBody,
        };
        Self::new(kind, Some(&rejection))
    }
}

#[cfg(test)]
mod tests {
    use wallet_core::amount::Ppm;
    use wallet_core::fee_limit::LiquidityFeeLimits;

    use super::*;

    #[test]
    fn a_failed_sync_is_a_temporary_problem_with_its_causes() {
        let problem = Problem::from(BalanceError::Sync(NodeError::WalletOperationFailed));
        assert_eq!(
            problem.details(),
            ProblemDetails {
                kind: "/problems/chain-sync-failed".to_string(),
                title: "Syncing with the chain failed",
                status: 503,
                detail: ProblemType::ChainSyncFailed.detail(),
                causes: vec![
                    "syncing the node with the chain before reading its balance".to_string(),
                    NodeError::WalletOperationFailed.to_string(),
                ],
                fields: Map::new(),
            }
        );
    }

    #[test]
    fn a_sync_refused_by_a_stopped_node_is_the_wallet_stopping() {
        let problem = Problem::from(BalanceError::Sync(NodeError::NotRunning));
        assert_eq!(problem.details().kind, "/problems/stopping");
    }

    #[test]
    fn a_balance_cut_short_by_the_runtime_is_the_wallet_stopping() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let cancelled = runtime.block_on(async {
            let task = tokio::spawn(std::future::pending::<()>());
            task.abort();
            task.await.unwrap_err()
        });
        let problem = Problem::from(BalanceError::Shutdown(cancelled));
        assert_eq!(problem.details().kind, "/problems/stopping");
    }

    fn limits() -> LiquidityFeeLimits {
        LiquidityFeeLimits {
            max_proportional: Ppm(10_000),
            max_total: Msat(5_000_000),
        }
    }

    #[test]
    fn a_fee_over_its_limit_names_the_cap_and_the_limits_that_set_it() {
        let amount = Msat(1_000_000_000);
        let details = Problem::from(ReceiveError::FeeOverCap {
            amount,
            cap: limits().opening_fee_cap(amount),
        })
        .details();
        assert_eq!(details.status, 422);
        assert_eq!(details.kind, "/problems/liquidity-fee-over-limit");
        assert_eq!(details.fields["limit_msat"], "5000000");
        assert_eq!(
            details.fields["set_by"],
            serde_json::json!(["max_liquidity_fee_msat"])
        );
    }

    #[test]
    fn a_liquidity_request_that_failed_is_temporary_as_a_timeout_is_one() {
        let liquidity = |source| ReceiveError::Liquidity {
            amount: Msat(1),
            cap: limits().opening_fee_cap(Msat(1)),
            source,
        };
        let status = |error| Problem::from(error).details().status;
        assert_eq!(
            status(liquidity(NodeError::LiquiditySourceUnavailable)),
            503
        );
        assert_eq!(status(liquidity(NodeError::LiquidityRequestFailed)), 503);
    }

    #[test]
    fn an_invoice_made_but_not_recorded_says_so() {
        let details = Problem::from(ReceiveError::Record {
            payment_hash: wallet_node::PaymentHash([1; 32]),
            path: "/wallet/invoices/01".to_string(),
            source: std::io::Error::other("disk full"),
        })
        .details();
        assert_eq!(details.status, 500);
        assert_eq!(details.kind, "/problems/invoice-unrecorded");
    }
}
