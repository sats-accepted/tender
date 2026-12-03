//! Spec 01, The API: an error as RFC 9457 Problem Details.

use std::error::Error;

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::http::HeaderValue;
use axum::http::StatusCode;
use axum::http::header::{CONTENT_TYPE, LOCATION};
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use serde_json::{Map, Value};
use utoipa::ToSchema;
use wallet_core::amount::Msat;
use wallet_core::error::ErrorKind;
use wallet_core::report::chain;
use wallet_node::{BalanceError, ChannelsError, InvoiceError, PayError, ReceiveError};

/// Maps the library's failure kind to its HTTP status.
fn status_for(kind: ErrorKind) -> StatusCode {
    match kind {
        ErrorKind::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        ErrorKind::Rule => StatusCode::UNPROCESSABLE_ENTITY,
        ErrorKind::State => StatusCode::CONFLICT,
        ErrorKind::Transient => StatusCode::SERVICE_UNAVAILABLE,
    }
}

/// Failure modes decided at the HTTP boundary alone (syntax, routing, content type).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HttpProblem {
    BodyNotJson,
    BodyTooLarge,
    InvoiceUnparseable,
    MalformedBody,
    MethodNotAllowed,
    NotFound,
}

impl HttpProblem {
    fn status(self) -> StatusCode {
        match self {
            Self::BodyNotJson => StatusCode::UNSUPPORTED_MEDIA_TYPE,
            Self::BodyTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Self::InvoiceUnparseable | Self::MalformedBody => StatusCode::BAD_REQUEST,
            Self::MethodNotAllowed => StatusCode::METHOD_NOT_ALLOWED,
            Self::NotFound => StatusCode::NOT_FOUND,
        }
    }

    fn slug(self) -> &'static str {
        match self {
            Self::BodyNotJson => "body-not-json",
            Self::BodyTooLarge => "body-too-large",
            Self::InvoiceUnparseable => "invoice-unparseable",
            Self::MalformedBody => "malformed-body",
            Self::MethodNotAllowed => "method-not-allowed",
            Self::NotFound => "not-found",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::BodyNotJson => "The body is not JSON",
            Self::BodyTooLarge => "The body is too large",
            Self::InvoiceUnparseable => "The invoice does not parse",
            Self::MalformedBody => "The body does not fit the request",
            Self::MethodNotAllowed => "Method not allowed",
            Self::NotFound => "No such resource",
        }
    }

    fn detail(self) -> &'static str {
        match self {
            Self::BodyNotJson => "Send the body as JSON, with Content-Type: application/json.",
            Self::BodyTooLarge => "Send a smaller body.",
            Self::InvoiceUnparseable => {
                "Send a BOLT11 invoice in `bolt11`; its causes say what is wrong."
            }
            Self::MalformedBody => "Fix the body as its causes say; /openapi.json describes it.",
            Self::MethodNotAllowed => {
                "This resource takes only the methods its Allow header lists."
            }
            Self::NotFound => "Nothing is at this path; /openapi.json lists the paths there are.",
        }
    }
}

/// Failure modes reported by the library; their HTTP status comes from `ErrorKind`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WalletProblem {
    AboveChannelLimit,
    AmountGiven,
    AmountMissing,
    ChannelUnusable,
    ClockBeforeEpoch,
    DescriptionTooLong,
    EventsEnded,
    InvoiceExpired,
    InvoiceFailed,
    InvoiceUnreadable,
    InvoiceUnrecorded,
    LimitMissing,
    LiquidityFeeOverLimit,
    LiquidityRequestFailed,
    LspUnavailable,
    NoChannel,
    OwnInvoice,
    PaymentExists,
    PaymentsUnreadable,
    RecordFailed,
    SendRefused,
    Stopping,
    ZeroAmount,
}

impl WalletProblem {
    fn slug(self) -> &'static str {
        match self {
            Self::AboveChannelLimit => "above-channel-limit",
            Self::AmountGiven => "amount-given",
            Self::AmountMissing => "amount-missing",
            Self::ChannelUnusable => "channel-unusable",
            Self::ClockBeforeEpoch => "clock-before-epoch",
            Self::DescriptionTooLong => "description-too-long",
            Self::EventsEnded => "events-ended",
            Self::InvoiceExpired => "invoice-expired",
            Self::InvoiceFailed => "invoice-failed",
            Self::InvoiceUnreadable => "invoice-unreadable",
            Self::InvoiceUnrecorded => "invoice-unrecorded",
            Self::LimitMissing => "limit-missing",
            Self::LiquidityFeeOverLimit => "liquidity-fee-over-limit",
            Self::LiquidityRequestFailed => "liquidity-request-failed",
            Self::LspUnavailable => "lsp-unavailable",
            Self::NoChannel => "no-channel",
            Self::OwnInvoice => "own-invoice",
            Self::PaymentExists => "payment-exists",
            Self::PaymentsUnreadable => "payments-unreadable",
            Self::RecordFailed => "record-failed",
            Self::SendRefused => "send-refused",
            Self::Stopping => "stopping",
            Self::ZeroAmount => "zero-amount",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::AboveChannelLimit => "The amount is over the channel's limit",
            Self::AmountGiven => "The invoice names its own amount",
            Self::AmountMissing => "The invoice names no amount",
            Self::ChannelUnusable => "The channel with the LSP is not usable",
            Self::ClockBeforeEpoch => "The clock is before the Unix epoch",
            Self::DescriptionTooLong => "The description does not fit in an invoice",
            Self::EventsEnded => "The wallet's events have ended",
            Self::InvoiceExpired => "The invoice has expired",
            Self::InvoiceFailed => "Making the invoice failed",
            Self::InvoiceUnreadable => "The invoice's record cannot be read",
            Self::InvoiceUnrecorded => "The invoice was made but not recorded",
            Self::LimitMissing => "A fee limit is missing",
            Self::LiquidityFeeOverLimit => "The LSP's fee is over the limit",
            Self::LiquidityRequestFailed => "Buying liquidity from the LSP failed",
            Self::LspUnavailable => "The LSP is not reachable",
            Self::NoChannel => "The wallet has no channel yet",
            Self::OwnInvoice => "The invoice is the wallet's own",
            Self::PaymentExists => "A send to this invoice is pending or succeeded",
            Self::PaymentsUnreadable => "The node's payments cannot be read",
            Self::RecordFailed => "A record of the wallet's cannot be read or written",
            Self::SendRefused => "The node refused the send",
            Self::Stopping => "The wallet is stopping",
            Self::ZeroAmount => "The amount is zero",
        }
    }

    fn detail(self) -> &'static str {
        match self {
            Self::AboveChannelLimit => {
                "The channel with the LSP takes no payment over `limit_msat`, and for now no \
                 splice lifts that limit past what the channel opened with; receive at most \
                 `limit_msat` per invoice."
            }
            Self::AmountGiven => "Leave `amount_msat` out: this invoice names the amount it asks.",
            Self::AmountMissing => "Name the amount to send in `amount_msat`.",
            Self::ChannelUnusable => {
                "The channel with the LSP did not come back in time; ask again once it has."
            }
            Self::ClockBeforeEpoch => "Set the system clock right.",
            Self::DescriptionTooLong => "Shorten the description.",
            Self::EventsEnded => {
                "The wallet's event loop has ended, so no event follows; restart the daemon."
            }
            Self::InvoiceExpired => "Ask the payee for a new invoice.",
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
                "The LSP asks more than `limit_msat`, the daemon's liquidity-fee limit or the \
                 amount itself, whichever is smaller; raise the limit, or receive an amount its \
                 fee fits."
            }
            Self::LiquidityRequestFailed => {
                "The LSP did not answer, or offered nothing for this amount; ask again, or try \
                 another amount."
            }
            Self::LspUnavailable => "The wallet cannot reach the LSP; ask again once it can.",
            Self::NoChannel => "Receive a payment first: the first receive opens the channel.",
            Self::OwnInvoice => "Pay an invoice another wallet made.",
            Self::PaymentExists => "Read the send at the path in Location.",
            Self::PaymentsUnreadable => {
                "The node's payment store could not be read; its causes say why."
            }
            Self::RecordFailed => {
                "The wallet could not read or write its record of a send; its causes say which."
            }
            Self::SendRefused => {
                "Its causes say why; a route within the fee limit may be missing, so raising the limit may help."
            }
            Self::Stopping => "The wallet is stopping; ask again once it has started.",
            Self::ZeroAmount => "Ask for an amount above zero.",
        }
    }
}

/// A field of a request that a problem names.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RequestField {
    RoutingFeeMsat,
}

impl RequestField {
    pub fn name(self) -> &'static str {
        match self {
            Self::RoutingFeeMsat => "max_routing_fee_msat",
        }
    }
}

/// A problem's own structured field, named apart from every standard member.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Field {
    /// The request field a missing limit belongs in.
    Limit(RequestField),
    /// The limit that refused the request, in millisatoshis.
    LimitMsat(Msat),
}

impl Field {
    fn entry(&self) -> (String, Value) {
        let (name, value) = match self {
            Self::Limit(field) => ("limit", field.name().into()),
            Self::LimitMsat(msat) => ("limit_msat", msat.0.to_string().into()),
        };
        (name.to_string(), value)
    }
}

/// What kind of problem an error answer carries.
#[derive(Clone, Copy)]
enum Kind {
    Http(HttpProblem),
    Wallet(WalletProblem, ErrorKind),
}

impl Kind {
    fn status(self) -> StatusCode {
        match self {
            Self::Http(problem) => problem.status(),
            Self::Wallet(_, kind) => status_for(kind),
        }
    }

    fn slug(self) -> &'static str {
        match self {
            Self::Http(problem) => problem.slug(),
            Self::Wallet(problem, _) => problem.slug(),
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::Http(problem) => problem.title(),
            Self::Wallet(problem, _) => problem.title(),
        }
    }

    fn detail(self) -> &'static str {
        match self {
            Self::Http(problem) => problem.detail(),
            Self::Wallet(problem, _) => problem.detail(),
        }
    }
}

/// An error the API answers with: its kind, own fields, and every cause it carries.
pub struct Problem {
    kind: Kind,
    fields: Vec<Field>,
    causes: Vec<String>,
    /// The resource the problem is about, for its `Location` header.
    location: Option<String>,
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
    fn new(kind: Kind, error: Option<&(dyn Error + 'static)>) -> Self {
        Self {
            kind,
            fields: Vec::new(),
            causes: error.map(chain).unwrap_or_default(),
            location: None,
        }
    }

    pub fn http(kind: HttpProblem) -> Self {
        Self::new(Kind::Http(kind), None)
    }

    pub fn http_because(kind: HttpProblem, error: &(dyn Error + 'static)) -> Self {
        Self::new(Kind::Http(kind), Some(error))
    }

    /// A problem from a library error, its status derived from `error_kind`.
    pub fn wallet(
        problem: WalletProblem,
        error_kind: ErrorKind,
        error: &(dyn Error + 'static),
    ) -> Self {
        Self::new(Kind::Wallet(problem, error_kind), Some(error))
    }

    /// A problem from a library error with no cause chain, its status derived from `error_kind`.
    pub fn wallet_of(problem: WalletProblem, error_kind: ErrorKind) -> Self {
        Self::new(Kind::Wallet(problem, error_kind), None)
    }

    /// The problem, pointing at the resource at `path`.
    pub fn at(mut self, path: String) -> Self {
        self.location = Some(path);
        self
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
        let location = self.location.clone();
        let mut response = (
            status,
            [(CONTENT_TYPE, "application/problem+json")],
            Json(self.details()),
        )
            .into_response();
        if let Some(value) = location.and_then(|path| HeaderValue::try_from(path).ok()) {
            response.headers_mut().insert(LOCATION, value);
        }
        response
    }
}

impl From<BalanceError> for Problem {
    fn from(error: BalanceError) -> Self {
        let problem = match &error {
            BalanceError::Shutdown(_) => WalletProblem::Stopping,
        };
        Self::wallet(problem, error.kind(), &error)
    }
}

impl From<ChannelsError> for Problem {
    fn from(error: ChannelsError) -> Self {
        let problem = match &error {
            ChannelsError::Shutdown(_) => WalletProblem::Stopping,
        };
        Self::wallet(problem, error.kind(), &error)
    }
}

impl From<InvoiceError> for Problem {
    fn from(error: InvoiceError) -> Self {
        let problem = match &error {
            InvoiceError::Clock { .. } => WalletProblem::ClockBeforeEpoch,
            InvoiceError::Corrupt { .. }
            | InvoiceError::CorruptFailure { .. }
            | InvoiceError::Mismatched { .. }
            | InvoiceError::NotText { .. }
            | InvoiceError::Store(_) => WalletProblem::InvoiceUnreadable,
            InvoiceError::NotRunning { .. } | InvoiceError::Shutdown { .. } => {
                WalletProblem::Stopping
            }
            InvoiceError::Payments { .. } | InvoiceError::Unrecorded { .. } => {
                WalletProblem::PaymentsUnreadable
            }
        };
        Self::wallet(problem, error.kind(), &error)
    }
}

impl From<ReceiveError> for Problem {
    fn from(error: ReceiveError) -> Self {
        let problem = |kind| Self::wallet(kind, error.kind(), &error);
        match &error {
            ReceiveError::AboveChannelLimit { limit, .. } => {
                problem(WalletProblem::AboveChannelLimit).with(Field::LimitMsat(*limit))
            }
            ReceiveError::AmountZero => problem(WalletProblem::ZeroAmount),
            ReceiveError::ChannelInvoice { .. } | ReceiveError::Invoice { .. } => {
                problem(WalletProblem::InvoiceFailed)
            }
            ReceiveError::Description { .. } => problem(WalletProblem::DescriptionTooLong),
            ReceiveError::FeeOverLimit { amount, limit } => {
                problem(WalletProblem::LiquidityFeeOverLimit)
                    .with(Field::LimitMsat(limit.cap(*amount)))
            }
            // LDK Node also answers a request that timed out with `LiquidityRequestFailed`.
            ReceiveError::Liquidity { .. } => problem(WalletProblem::LiquidityRequestFailed),
            ReceiveError::LspUnavailable { .. } => problem(WalletProblem::LspUnavailable),
            ReceiveError::NotRunning { .. } | ReceiveError::Shutdown { .. } => {
                problem(WalletProblem::Stopping)
            }
            ReceiveError::Record { .. } => problem(WalletProblem::InvoiceUnrecorded),
            ReceiveError::Unusable { .. } => problem(WalletProblem::ChannelUnusable),
        }
    }
}

impl From<PayError> for Problem {
    fn from(error: PayError) -> Self {
        let problem = |kind| Self::wallet(kind, error.kind(), &error);
        match &error {
            PayError::AmountGiven { .. } => problem(WalletProblem::AmountGiven),
            PayError::AmountMissing { .. } => problem(WalletProblem::AmountMissing),
            PayError::AmountZero { .. } => problem(WalletProblem::ZeroAmount),
            PayError::Duplicate { payment_hash, .. }
            | PayError::DuplicateRaced { payment_hash, .. } => {
                problem(WalletProblem::PaymentExists).at(super::payments::path_of(*payment_hash))
            }
            PayError::Expired { .. } => problem(WalletProblem::InvoiceExpired),
            PayError::FailureCorrupt { .. }
            | PayError::FailureNotText { .. }
            | PayError::Store(_) => problem(WalletProblem::RecordFailed),
            PayError::NoChannel { .. } => problem(WalletProblem::NoChannel),
            PayError::NotRunning { .. }
            | PayError::ReadShutdown { .. }
            | PayError::Shutdown { .. } => problem(WalletProblem::Stopping),
            PayError::OwnInvoice { .. } => problem(WalletProblem::OwnInvoice),
            PayError::Payment { .. } => problem(WalletProblem::PaymentsUnreadable),
            PayError::Send { .. } => problem(WalletProblem::SendRefused),
            PayError::Unusable { .. } => problem(WalletProblem::ChannelUnusable),
        }
    }
}

impl From<JsonRejection> for Problem {
    fn from(rejection: JsonRejection) -> Self {
        let kind = match &rejection {
            JsonRejection::MissingJsonContentType(_) => HttpProblem::BodyNotJson,
            rejection if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE => {
                HttpProblem::BodyTooLarge
            }
            _ => HttpProblem::MalformedBody,
        };
        Self::http_because(kind, &rejection)
    }
}

#[cfg(test)]
mod tests {
    use wallet_core::fee_limit::MaxLiquidityFee;
    use wallet_node::NodeError;

    use super::*;

    fn cancelled() -> tokio::task::JoinError {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let task = tokio::spawn(std::future::pending::<()>());
            task.abort();
            task.await.unwrap_err()
        })
    }

    #[test]
    fn each_error_kind_maps_to_its_http_status() {
        assert_eq!(
            status_for(ErrorKind::Internal),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(
            status_for(ErrorKind::Rule),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(status_for(ErrorKind::State), StatusCode::CONFLICT);
        assert_eq!(
            status_for(ErrorKind::Transient),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[test]
    fn a_balance_cut_short_by_the_runtime_is_the_wallet_stopping() {
        let problem = Problem::from(BalanceError::Shutdown(cancelled()));
        assert_eq!(problem.details().kind, "/problems/stopping");
    }

    #[test]
    fn a_channel_list_cut_short_by_the_runtime_is_the_wallet_stopping() {
        let problem = Problem::from(ChannelsError::Shutdown(cancelled()));
        assert_eq!(problem.details().kind, "/problems/stopping");
    }

    #[test]
    fn a_receive_of_zero_is_refused() {
        let details = Problem::from(ReceiveError::AmountZero).details();
        assert_eq!(details.status, 422);
        assert_eq!(details.kind, "/problems/zero-amount");
    }

    #[test]
    fn a_receive_over_the_channels_limit_is_refused_with_the_limit() {
        let details = Problem::from(ReceiveError::AboveChannelLimit {
            amount: Msat(6_000_000),
            limit: Msat(5_000_000),
        })
        .details();
        assert_eq!(details.status, 422);
        assert_eq!(details.kind, "/problems/above-channel-limit");
        assert_eq!(details.fields["limit_msat"], "5000000");
    }

    #[test]
    fn a_fee_over_its_limit_names_the_limit() {
        let details = Problem::from(ReceiveError::FeeOverLimit {
            amount: Msat(1_000_000_000),
            limit: MaxLiquidityFee(Msat(5_000_000)),
        })
        .details();
        assert_eq!(details.status, 422);
        assert_eq!(details.kind, "/problems/liquidity-fee-over-limit");
        assert_eq!(details.fields["limit_msat"], "5000000");
    }

    #[test]
    fn a_fee_over_an_amount_below_the_limit_names_the_amount() {
        let details = Problem::from(ReceiveError::FeeOverLimit {
            amount: Msat(1_000),
            limit: MaxLiquidityFee(Msat(5_000_000)),
        })
        .details();
        assert_eq!(details.fields["limit_msat"], "1000");
    }

    #[test]
    fn a_liquidity_request_that_failed_is_temporary_as_a_timeout_is_one() {
        let unavailable = Problem::from(ReceiveError::LspUnavailable {
            amount: Msat(1),
            limit: MaxLiquidityFee(Msat(1)),
            source: NodeError::LiquiditySourceUnavailable,
        })
        .details();
        assert_eq!(unavailable.status, 503);
        assert_eq!(unavailable.kind, "/problems/lsp-unavailable");
        let failed = Problem::from(ReceiveError::Liquidity {
            amount: Msat(1),
            limit: MaxLiquidityFee(Msat(1)),
            source: NodeError::LiquidityRequestFailed,
        })
        .details();
        assert_eq!(failed.status, 503);
        assert_eq!(failed.kind, "/problems/liquidity-request-failed");
    }

    #[test]
    fn a_send_already_made_is_a_conflict_pointing_at_it() {
        let hash = wallet_node::PaymentHash([7; 32]);
        let path = format!("/payments/{}", "07".repeat(32));
        let found = Problem::from(PayError::Duplicate {
            payment_hash: hash,
            state: wallet_node::SendState::Pending,
        });
        assert_eq!(found.location.as_deref(), Some(path.as_str()));
        assert_eq!(found.details().status, 409);
        let raced = Problem::from(PayError::DuplicateRaced {
            payment_hash: hash,
            max_fee: wallet_core::fee_limit::MaxRoutingFee(Msat(1)),
            source: NodeError::DuplicatePayment,
        });
        assert_eq!(raced.location.as_deref(), Some(path.as_str()));
        assert_eq!(raced.details().status, 409);
    }

    #[test]
    fn a_send_the_node_refuses_is_the_requests_error_with_its_causes() {
        let error = PayError::Send {
            payment_hash: wallet_node::PaymentHash([7; 32]),
            max_fee: wallet_core::fee_limit::MaxRoutingFee(Msat(1)),
            source: NodeError::PaymentSendingFailed,
        };
        assert_eq!(
            Problem::from(error).details(),
            ProblemDetails {
                kind: "/problems/send-refused".to_string(),
                title: WalletProblem::SendRefused.title(),
                status: 422,
                detail: WalletProblem::SendRefused.detail(),
                causes: vec![
                    format!(
                        "sending payment {} within 1 msat of routing fees",
                        "07".repeat(32)
                    ),
                    NodeError::PaymentSendingFailed.to_string(),
                ],
                fields: Map::new(),
            }
        );
    }

    #[test]
    fn an_invoice_made_but_not_recorded_says_so() {
        let details = Problem::from(ReceiveError::Record {
            payment_hash: wallet_node::PaymentHash([1; 32]),
            source: wallet_node::StoreError::Newer {
                path: "/wallet/wallet.sqlite".to_string(),
                found: 2,
                known: 1,
            },
        })
        .details();
        assert_eq!(details.status, 500);
        assert_eq!(details.kind, "/problems/invoice-unrecorded");
    }
}
