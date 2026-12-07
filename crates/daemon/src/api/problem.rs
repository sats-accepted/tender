//! Spec 01, The API: an error as RFC 9457 Problem Details.

use std::collections::BTreeSet;
use std::error::Error;
use std::time::Duration;

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::http::HeaderValue;
use axum::http::StatusCode;
use axum::http::header::{CONTENT_TYPE, LOCATION};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use tender_api::{PROBLEM_PREFIX, ProblemDetails};
use tender_core::amount::Msat;
use tender_core::error::ErrorKind;
use tender_core::quote::{PaymentSizes, Refusal};
use tender_core::report::chain;
use tender_node::{BalanceError, ChannelsError, InvoiceError, PayError, ReceiveError};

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
pub(super) enum HttpProblem {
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
pub(super) enum WalletProblem {
    AmountGiven,
    AmountMissing,
    AmountOutsideSizes,
    ChannelUnusable,
    ClockBeforeEpoch,
    DescriptionTooLong,
    EventsEnded,
    ExpiryTooLong,
    InvoiceExpired,
    InvoiceFailed,
    InvoiceUnreadable,
    InvoiceUnrecorded,
    LiquidityFeeOverLimit,
    LiquidityRequestFailed,
    LspUnavailable,
    NoChannel,
    NoQuotes,
    NoSnapshot,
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
            Self::AmountGiven => "amount-given",
            Self::AmountMissing => "amount-missing",
            Self::AmountOutsideSizes => "amount-outside-sizes",
            Self::ChannelUnusable => "channel-unusable",
            Self::ClockBeforeEpoch => "clock-before-epoch",
            Self::DescriptionTooLong => "description-too-long",
            Self::EventsEnded => "events-ended",
            Self::ExpiryTooLong => "expiry-too-long",
            Self::InvoiceExpired => "invoice-expired",
            Self::InvoiceFailed => "invoice-failed",
            Self::InvoiceUnreadable => "invoice-unreadable",
            Self::InvoiceUnrecorded => "invoice-unrecorded",
            Self::LiquidityFeeOverLimit => "liquidity-fee-over-limit",
            Self::LiquidityRequestFailed => "liquidity-request-failed",
            Self::LspUnavailable => "lsp-unavailable",
            Self::NoChannel => "no-channel",
            Self::NoQuotes => "no-quotes",
            Self::NoSnapshot => "no-snapshot",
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
            Self::AmountGiven => "The invoice names its own amount",
            Self::AmountMissing => "The invoice names no amount",
            Self::AmountOutsideSizes => "The LSP does not serve this amount",
            Self::ChannelUnusable => "The channel with the LSP is not usable",
            Self::ClockBeforeEpoch => "The clock is before the Unix epoch",
            Self::DescriptionTooLong => "The description does not fit in an invoice",
            Self::EventsEnded => "The wallet's events have ended",
            Self::ExpiryTooLong => "The invoice would outlast the LSP's quotes",
            Self::InvoiceExpired => "The invoice has expired",
            Self::InvoiceFailed => "Making the invoice failed",
            Self::InvoiceUnreadable => "The invoice's record cannot be read",
            Self::InvoiceUnrecorded => "The invoice was made but not recorded",
            Self::LiquidityFeeOverLimit => "The LSP's fee is over the limit",
            Self::LiquidityRequestFailed => "Buying liquidity from the LSP failed",
            Self::LspUnavailable => "The LSP is not reachable",
            Self::NoChannel => "The wallet has no channel yet",
            Self::NoQuotes => "The LSP sells no liquidity for now",
            Self::NoSnapshot => "No route without a snapshot of the network",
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
            Self::AmountGiven => "Leave `amount_msat` out: this invoice names the amount it asks.",
            Self::AmountMissing => "Name the amount to send in `amount_msat`.",
            Self::AmountOutsideSizes => {
                "The receive needs inbound liquidity, which the LSP sells for the payments in \
                 `payment_sizes`; receive an amount within them."
            }
            Self::ChannelUnusable => {
                "The channel with the LSP did not come back in time; ask again once it has."
            }
            Self::ClockBeforeEpoch => "Set the system clock right.",
            Self::DescriptionTooLong => "Shorten the description.",
            Self::EventsEnded => {
                "The wallet's event loop has ended, so no event follows; restart the daemon."
            }
            Self::ExpiryTooLong => {
                "The receive needs inbound liquidity, and the LSP's quotes back an invoice of at \
                 most `longest_expiry_secs`; ask for a shorter `expiry_secs`."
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
            Self::LiquidityFeeOverLimit => {
                "The LSP asks `fee_msat`, more than `limit_msat`, the most this receive may pay. \
                 Raise the daemon's --max-liquidity-fee-ppm, and --max-liquidity-fee-msat if it \
                 is set, or receive an amount in `payment_sizes` whose fee fits; a fee is always \
                 below the amount."
            }
            Self::LiquidityRequestFailed => {
                "The LSP did not answer, or refused the buy; ask again, or try another amount."
            }
            Self::LspUnavailable => "The wallet cannot reach the LSP; ask again once it can.",
            Self::NoChannel => "Receive a payment first: the first receive opens the channel.",
            Self::NoQuotes => {
                "The LSP answered with no quote that can back an invoice; ask again later."
            }
            Self::NoSnapshot => {
                "The wallet could not fetch its first snapshot of the network from its RGS server, \
                 and found no route on the invoice's route hints alone. Ask again once the server \
                 answers; if the hints reach the payee, the fee limit or the channel's balance may \
                 be why."
            }
            Self::OwnInvoice => "Pay an invoice another wallet made.",
            Self::PaymentExists => "Read the send at the path in Location.",
            Self::PaymentsUnreadable => {
                "The node's payment store could not be read; its causes say why."
            }
            Self::RecordFailed => {
                "The wallet could not read or write its record of a send; its causes say which."
            }
            Self::SendRefused => {
                "Its causes say why; if no route was found, raising the fee limit may help."
            }
            Self::Stopping => "The wallet is stopping; ask again once it has started.",
            Self::ZeroAmount => "Ask for an amount above zero.",
        }
    }
}

/// A problem's own structured field, named apart from every standard member.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Field {
    /// What the LSP asks, in millisatoshis.
    FeeMsat(Msat),
    /// The limit that refused the request, in millisatoshis.
    LimitMsat(Msat),
    /// The longest an invoice may last, in seconds.
    LongestExpirySecs(Duration),
    /// The payment sizes the LSP serves, in millisatoshis.
    PaymentSizes(BTreeSet<PaymentSizes>),
}

impl Field {
    fn entry(&self) -> (String, Value) {
        let (name, value) = match self {
            Self::FeeMsat(msat) => ("fee_msat", msat.0.to_string().into()),
            Self::LimitMsat(msat) => ("limit_msat", msat.0.to_string().into()),
            Self::LongestExpirySecs(longest) => ("longest_expiry_secs", longest.as_secs().into()),
            Self::PaymentSizes(sizes) => (
                "payment_sizes",
                sizes
                    .iter()
                    .map(|PaymentSizes { min, max }| {
                        json!({"min_msat": min.0.to_string(), "max_msat": max.0.to_string()})
                    })
                    .collect(),
            ),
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
pub(super) struct Problem {
    kind: Kind,
    fields: Vec<Field>,
    causes: Vec<String>,
    /// The resource the problem is about, for its `Location` header.
    location: Option<String>,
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

    pub(super) fn http(kind: HttpProblem) -> Self {
        Self::new(Kind::Http(kind), None)
    }

    pub(super) fn http_because(kind: HttpProblem, error: &(dyn Error + 'static)) -> Self {
        Self::new(Kind::Http(kind), Some(error))
    }

    /// A problem from a library error, its status derived from `error_kind`.
    pub(super) fn wallet(
        problem: WalletProblem,
        error_kind: ErrorKind,
        error: &(dyn Error + 'static),
    ) -> Self {
        Self::new(Kind::Wallet(problem, error_kind), Some(error))
    }

    /// The problem, pointing at the resource at `path`.
    fn at(mut self, path: String) -> Self {
        self.location = Some(path);
        self
    }

    /// The problem with one more field of its own.
    pub(super) fn with(mut self, field: Field) -> Self {
        self.fields.push(field);
        self
    }

    fn details(self) -> ProblemDetails {
        ProblemDetails {
            kind: format!("{PROBLEM_PREFIX}{}", self.kind.slug()),
            title: self.kind.title().to_string(),
            status: self.kind.status().as_u16(),
            detail: self.kind.detail().to_string(),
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
            ReceiveError::AmountZero => problem(WalletProblem::ZeroAmount),
            ReceiveError::ChannelInvoice { .. } | ReceiveError::Invoice { .. } => {
                problem(WalletProblem::InvoiceFailed)
            }
            ReceiveError::Description { .. } => problem(WalletProblem::DescriptionTooLong),
            ReceiveError::Liquidity { .. } => problem(WalletProblem::LiquidityRequestFailed),
            ReceiveError::LspUnavailable { .. } => problem(WalletProblem::LspUnavailable),
            ReceiveError::NotRunning { .. } | ReceiveError::Shutdown { .. } => {
                problem(WalletProblem::Stopping)
            }
            ReceiveError::Quote { source, .. } => match source {
                Refusal::AmountOutsideSizes { sizes } => problem(WalletProblem::AmountOutsideSizes)
                    .with(Field::PaymentSizes(sizes.clone())),
                Refusal::ExpiryTooLong { longest, .. } => {
                    problem(WalletProblem::ExpiryTooLong).with(Field::LongestExpirySecs(*longest))
                }
                Refusal::FeeOverLimit { fee, limit, sizes } => {
                    problem(WalletProblem::LiquidityFeeOverLimit)
                        .with(Field::FeeMsat(*fee))
                        .with(Field::LimitMsat(*limit))
                        .with(Field::PaymentSizes(sizes.clone()))
                }
                Refusal::NoQuotes => problem(WalletProblem::NoQuotes),
            },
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
            PayError::NoSnapshot { .. } => problem(WalletProblem::NoSnapshot),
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
    use tender_node::NodeError;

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

    fn refused(source: Refusal) -> ProblemDetails {
        Problem::from(ReceiveError::Quote {
            amount: Msat(300_000_000),
            source,
        })
        .details()
    }

    fn sizes() -> BTreeSet<PaymentSizes> {
        [PaymentSizes {
            min: Msat(1_000_000),
            max: Msat(1_000_000_000),
        }]
        .into()
    }

    #[test]
    fn a_fee_over_its_limit_names_the_fee_the_limit_and_the_sizes() {
        let details = refused(Refusal::FeeOverLimit {
            fee: Msat(3_000_000),
            limit: Msat(2_000_000),
            sizes: sizes(),
        });
        assert_eq!(details.status, 422);
        assert_eq!(details.kind, "/problems/liquidity-fee-over-limit");
        assert_eq!(
            Value::from(details.fields),
            json!({
                "fee_msat": "3000000",
                "limit_msat": "2000000",
                "payment_sizes": [{"min_msat": "1000000", "max_msat": "1000000000"}],
            })
        );
    }

    #[test]
    fn an_amount_the_lsp_does_not_serve_names_the_sizes_it_does() {
        let details = refused(Refusal::AmountOutsideSizes { sizes: sizes() });
        assert_eq!(details.status, 422);
        assert_eq!(details.kind, "/problems/amount-outside-sizes");
        assert_eq!(
            Value::from(details.fields),
            json!({"payment_sizes": [{"min_msat": "1000000", "max_msat": "1000000000"}]})
        );
    }

    #[test]
    fn an_expiry_past_every_quote_names_the_longest() {
        let details = refused(Refusal::ExpiryTooLong {
            expiry: Duration::from_hours(168),
            longest: Duration::from_mins(2_869),
        });
        assert_eq!(details.status, 422);
        assert_eq!(details.kind, "/problems/expiry-too-long");
        assert_eq!(details.fields["longest_expiry_secs"], 172_140);
    }

    #[test]
    fn an_lsp_that_quotes_nothing_is_temporary() {
        let details = refused(Refusal::NoQuotes);
        assert_eq!(details.status, 503);
        assert_eq!(details.kind, "/problems/no-quotes");
    }

    #[test]
    fn a_liquidity_request_that_failed_is_temporary_as_a_timeout_is_one() {
        let unavailable = Problem::from(ReceiveError::LspUnavailable {
            amount: Msat(1),
            source: NodeError::LiquiditySourceUnavailable,
        })
        .details();
        assert_eq!(unavailable.status, 503);
        assert_eq!(unavailable.kind, "/problems/lsp-unavailable");
        let failed = Problem::from(ReceiveError::Liquidity {
            amount: Msat(1),
            source: NodeError::LiquidityRequestFailed,
        })
        .details();
        assert_eq!(failed.status, 503);
        assert_eq!(failed.kind, "/problems/liquidity-request-failed");
    }

    #[test]
    fn a_send_already_made_is_a_conflict_pointing_at_it() {
        let hash = tender_node::PaymentHash([7; 32]);
        let path = format!("/payments/{}", "07".repeat(32));
        let found = Problem::from(PayError::Duplicate {
            payment_hash: hash,
            state: tender_node::SendState::Pending,
        });
        assert_eq!(found.location.as_deref(), Some(path.as_str()));
        assert_eq!(found.details().status, 409);
        let raced = Problem::from(PayError::DuplicateRaced {
            payment_hash: hash,
            max_fee: tender_core::fee_limit::MaxRoutingFee(Msat(1)),
            source: NodeError::DuplicatePayment,
        });
        assert_eq!(raced.location.as_deref(), Some(path.as_str()));
        assert_eq!(raced.details().status, 409);
    }

    #[test]
    fn a_send_the_node_refuses_is_the_requests_error_with_its_causes() {
        let error = PayError::Send {
            payment_hash: tender_node::PaymentHash([7; 32]),
            max_fee: tender_core::fee_limit::MaxRoutingFee(Msat(1)),
            source: NodeError::PaymentSendingFailed,
        };
        assert_eq!(
            Problem::from(error).details(),
            ProblemDetails {
                kind: "/problems/send-refused".to_string(),
                title: WalletProblem::SendRefused.title().to_string(),
                status: 422,
                detail: WalletProblem::SendRefused.detail().to_string(),
                causes: vec![
                    format!(
                        "sending payment {} within 1 msat of routing fees",
                        "07".repeat(32)
                    ),
                    NodeError::PaymentSendingFailed.to_string(),
                ],
                fields: serde_json::Map::new(),
            }
        );
    }

    #[test]
    fn a_send_with_no_snapshot_and_no_route_names_the_rgs_server_and_the_sync_failure() {
        let error = PayError::NoSnapshot {
            payment_hash: tender_node::PaymentHash([7; 32]),
            max_fee: tender_core::fee_limit::MaxRoutingFee(Msat(1)),
            rgs_url: "http://127.0.0.1:1".parse().unwrap(),
            source: NodeError::GossipUpdateTimeout,
        };
        let details = Problem::from(error).details();
        assert_eq!(details.status, 503);
        assert_eq!(details.kind, "/problems/no-snapshot");
        assert_eq!(
            details.causes,
            vec![
                format!(
                    "sending payment {} within 1 msat of routing fees: no route on the invoice's \
                     route hints alone, and no snapshot of the network from http://127.0.0.1:1",
                    "07".repeat(32)
                ),
                NodeError::GossipUpdateTimeout.to_string(),
            ]
        );
    }

    #[test]
    fn an_invoice_made_but_not_recorded_says_so() {
        let details = Problem::from(ReceiveError::Record {
            payment_hash: tender_node::PaymentHash([1; 32]),
            source: tender_node::StoreError::Newer {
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
