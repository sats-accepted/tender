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
use serde_json::{Map, Value, json};
use tender_api::{OnchainPaymentState, PROBLEM_PREFIX, ProblemDetails};
use tender_core::amount::{Msat, Sat};
use tender_core::error::ErrorKind;
use tender_core::fee_limit::MaxRoutingFee;
use tender_core::fee_rate::{FeeRate, MaxOnchainSendFeeRate, SatPerKvb};
use tender_core::network::Network;
use tender_core::onchain_send::SignedState;
use tender_core::quote::{PaymentSizes, Refusal};
use tender_core::report::chain;
use tender_core::to_self_delay::ToSelfDelay;
use tender_node::bitcoin::Txid;
use tender_node::{
    ActivityArithmeticError, ActivityEntryError, ActivityPageError, ActivityPageNext, AddressError,
    BalanceError, Bolt11SendAllError, BumpOnchainError, BumpOnchainReason, ChannelsError,
    CloseError, Found, InvoiceEntryError, InvoiceError, InvoicesError, LnurlError, LnurlSendError,
    Method, NameHint, NodeError, OnchainRefused, OnchainSendError, OnchainSendId,
    OnchainSendReason, OnchainSendState, PageNext, ParseInvoiceError, PayError, PaymentHash,
    RateRefused, ReceiveError, RecoverError, RoutingFeeError, ScanError, SendAllError, SettleError,
    SignedSplice, UnlockedSplice,
};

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
    AddressUnparseable,
    BodyNotJson,
    BodyTooLarge,
    FeeRateTooLow,
    InstructionsInconsistent,
    InvalidCursor,
    InvoiceUnparseable,
    MalformedBody,
    MalformedQuery,
    MethodNotAllowed,
    NotFound,
    TargetUnparseable,
}

impl HttpProblem {
    fn status(self) -> StatusCode {
        match self {
            Self::AddressUnparseable
            | Self::FeeRateTooLow
            | Self::InstructionsInconsistent
            | Self::InvalidCursor
            | Self::InvoiceUnparseable
            | Self::MalformedBody
            | Self::MalformedQuery
            | Self::TargetUnparseable => StatusCode::BAD_REQUEST,
            Self::BodyNotJson => StatusCode::UNSUPPORTED_MEDIA_TYPE,
            Self::BodyTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Self::MethodNotAllowed => StatusCode::METHOD_NOT_ALLOWED,
            Self::NotFound => StatusCode::NOT_FOUND,
        }
    }

    fn slug(self) -> &'static str {
        match self {
            Self::AddressUnparseable => "address-unparseable",
            Self::BodyNotJson => "body-not-json",
            Self::BodyTooLarge => "body-too-large",
            Self::FeeRateTooLow => "fee-rate-too-low",
            Self::InstructionsInconsistent => "instructions-inconsistent",
            Self::InvalidCursor => "invalid-cursor",
            Self::InvoiceUnparseable => "invoice-unparseable",
            Self::MalformedBody => "malformed-body",
            Self::MalformedQuery => "malformed-query",
            Self::MethodNotAllowed => "method-not-allowed",
            Self::NotFound => "not-found",
            Self::TargetUnparseable => "target-unparseable",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::AddressUnparseable => "The address does not parse",
            Self::BodyNotJson => "The body is not JSON",
            Self::BodyTooLarge => "The body is too large",
            Self::FeeRateTooLow => "The fee rate is below 0.1 sat/vB",
            Self::InstructionsInconsistent => "The payment methods disagree",
            Self::InvalidCursor => "The cursor is invalid",
            Self::InvoiceUnparseable => "The invoice does not parse",
            Self::MalformedBody => "The body does not fit the request",
            Self::MalformedQuery => "The query string is invalid",
            Self::MethodNotAllowed => "Method not allowed",
            Self::NotFound => "No such resource",
            Self::TargetUnparseable => "The target does not parse",
        }
    }

    fn detail(self) -> &'static str {
        match self {
            Self::AddressUnparseable => {
                "Send a valid Bitcoin address in `address`; its causes say what is wrong."
            }
            Self::BodyNotJson => "Send the body as JSON, with Content-Type: application/json.",
            Self::BodyTooLarge => "Send a smaller body.",
            Self::FeeRateTooLow => "fee rate must be at least 100 sat/kvB (0.1 sat/vB)",
            Self::InstructionsInconsistent => {
                "The payment methods in `bolt11` disagree, such as on the amount; its causes say \
                 how. Ask the payee for a BOLT11 invoice."
            }
            Self::InvalidCursor => {
                "Pass the opaque cursor returned in `next`, or omit `cursor` to start from the \
                 first page."
            }
            Self::InvoiceUnparseable => {
                "Send a BOLT11 invoice in `bolt11`: bare, behind `lightning:`, or in a BIP 321 \
                 `bitcoin:` URI. Its causes say what is wrong."
            }
            Self::MalformedBody => "Fix the body as its causes say; /openapi.json describes it.",
            Self::MalformedQuery => {
                "Fix the query parameters as its causes say; /openapi.json describes them."
            }
            Self::MethodNotAllowed => {
                "This resource takes only the methods its Allow header lists."
            }
            Self::NotFound => "Nothing is at this path; /openapi.json lists the paths there are.",
            Self::TargetUnparseable => {
                "Send a Lightning Address or an `lnurl1...` in `target`; its causes say what is \
                 wrong."
            }
        }
    }
}

/// Which operation is waiting on an in-flight splice or the splice slot.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SpliceWaiter {
    Bump,
    Close,
    OnchainSend,
    Receive,
}

/// Failure modes reported by the library; their HTTP status comes from `ErrorKind`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum WalletProblem {
    ActivityUnreadable,
    AddressFailed,
    AmountBelowDust {
        amount: Sat,
        limit: Sat,
    },
    AmountGiven,
    AmountMissing,
    AmountNotWholeSatoshis,
    AmountOutsideSizes {
        payment_sizes: BTreeSet<PaymentSizes>,
    },
    AmountOverLimit {
        /// The most one payment can carry now, routing fees included.
        limit: Msat,
    },
    Bolt12Unsupported,
    BumpFeeRateTooLow {
        fee_rate: SatPerKvb,
        min: FeeRate,
    },
    BumpInProgress {
        id: OnchainSendId,
    },
    BumpInsufficientFunds {
        fee_rate: SatPerKvb,
    },
    BumpRefused,
    ChannelAlreadyClosing,
    ChannelBusy,
    ChannelCloseFailed,
    ChannelUnusable {
        waited: bool,
    },
    ClaimInProgress,
    ClockBeforeEpoch,
    CloseUnresolved,
    DescriptionTooLong,
    DirectSendRefused,
    EventsEnded,
    ExpiryTooLong {
        longest_expiry: Duration,
    },
    FailStopped,
    FeeEstimateFailed,
    FeeRateBelowEstimate {
        estimate: FeeRate,
        named: SatPerKvb,
    },
    FeeRateOverLimit {
        estimate: FeeRate,
        limit: MaxOnchainSendFeeRate,
    },
    InvoiceExpired,
    InvoiceFailed,
    InvoiceUnreadable,
    InvoiceUnrecorded,
    LiquidityFeeOverLimit {
        /// What the LSP asks.
        fee: Msat,
        /// The most this receive may pay.
        limit: Msat,
        payment_sizes: BTreeSet<PaymentSizes>,
    },
    LiquidityRequestFailed,
    LspUnavailable,
    LnurlAmountOutsideSendable {
        amount: Msat,
        min: Msat,
        max: Msat,
    },
    LnurlBip353,
    LnurlInvalidAnswer,
    LnurlInvoiceRefused,
    LnurlRedirect,
    LnurlServiceRefused,
    LnurlTimedOut,
    LnurlUnreachable {
        hint: NameHint,
    },
    MethodUnsupported {
        method: Method,
    },
    MultipleChannels {
        count: usize,
    },
    NoChannel,
    NoChannelToClose,
    NoQuotes,
    NoSnapshot {
        bound_exceeded: bool,
    },
    NoUsableChannel,
    NothingToSend,
    OnchainAmountOverMaximum {
        max: Sat,
    },
    OnchainOnly,
    OnchainPaymentBusy,
    OnchainPaymentDuplicate {
        existing_id: OnchainSendId,
    },
    OnchainPaymentExists {
        id: OnchainSendId,
    },
    OnchainPaymentIdConflict {
        id: OnchainSendId,
    },
    OnchainPaymentNotBumpable {
        id: OnchainSendId,
    },
    OnchainPaymentNotConfirming {
        id: OnchainSendId,
        state: Box<OnchainSendState>,
    },
    OnchainSendFailed,
    /// The text names an invoice with a pending or succeeded send beside the one it pays.
    OtherInvoiceSent {
        payment_hash: PaymentHash,
        sent_payment_hash: PaymentHash,
    },
    OtherNetwork {
        found: Found,
        network: Network,
    },
    OwnInvoice,
    ParserContract,
    PaymentExists {
        payment_hash: PaymentHash,
    },
    PaymentsUnreadable,
    PeerDisconnected,
    RecordFailed,
    RecoveryBroadcastAmbiguous {
        txid: Txid,
    },
    RecoveryBroadcastRefused {
        txid: Txid,
    },
    RecoveryChainUnavailable,
    RecoveryFailed,
    RecoveryFeeRateBelowFloor,
    RecoveryFeeRateOverLimit {
        estimate: FeeRate,
        limit: MaxOnchainSendFeeRate,
    },
    RecoveryUnrecorded {
        txid: Txid,
    },
    RequiredParameter,
    SendAllAmountGiven,
    SendAllBelowMinimum {
        available: Msat,
        min: Msat,
        required_balance: Option<Msat>,
    },
    SendAllInsufficientForFee {
        limit: Msat,
        required_fee: MaxRoutingFee,
    },
    SendAllNoWholeSat {
        min: Msat,
        max: Msat,
    },
    SendAllNothing,
    SendRefused,
    /// Of `SendRefused`'s type, with the limits that may be why.
    SendRefusedOverLimit {
        /// The most one payment can carry now, routing fees included.
        limit: Msat,
        max_fee: MaxRoutingFee,
    },
    SpliceOutRefused,
    SpliceStarting {
        waiter: SpliceWaiter,
    },
    SpliceUnlocked {
        /// `None` until it is signed.
        signed: Option<SignedSplice<Txid>>,
        waiter: SpliceWaiter,
    },
    Stopping,
    StoreFreshnessUnproven,
    ToSelfDelayTooHigh {
        delay: ToSelfDelay,
        max: u32,
    },
    ZeroAmount,
}

impl WalletProblem {
    fn slug(&self) -> &'static str {
        match self {
            Self::ActivityUnreadable => "activity-unreadable",
            Self::AddressFailed => "address-failed",
            Self::AmountBelowDust { .. } => "amount-below-dust",
            Self::AmountGiven => "amount-given",
            Self::AmountMissing => "amount-missing",
            Self::AmountNotWholeSatoshis => "amount-not-whole-satoshis",
            Self::AmountOutsideSizes { .. } => "amount-outside-sizes",
            Self::AmountOverLimit { .. } => "amount-over-limit",
            Self::Bolt12Unsupported => "bolt12-unsupported",
            Self::BumpFeeRateTooLow { .. } => "bump-fee-rate-too-low",
            Self::BumpInProgress { .. } => "onchain-payment-bump-in-progress",
            Self::BumpInsufficientFunds { .. } => "bump-insufficient-funds",
            Self::BumpRefused => "bump-refused",
            Self::ChannelAlreadyClosing => "channel-already-closing",
            Self::ChannelBusy => "channel-busy",
            Self::ChannelCloseFailed => "channel-close-failed",
            Self::ChannelUnusable { .. } | Self::CloseUnresolved => "channel-unusable",
            Self::ClaimInProgress => "claim-in-progress",
            Self::ClockBeforeEpoch => "clock-before-epoch",
            Self::DescriptionTooLong => "description-too-long",
            Self::DirectSendRefused => "direct-send-refused",
            Self::EventsEnded => "events-ended",
            Self::ExpiryTooLong { .. } => "expiry-too-long",
            Self::FailStopped => "fail-stopped",
            Self::FeeEstimateFailed => "fee-estimate-failed",
            Self::FeeRateBelowEstimate { .. } => "fee-rate-below-estimate",
            Self::FeeRateOverLimit { .. } => "fee-rate-over-limit",
            Self::InvoiceExpired => "invoice-expired",
            Self::InvoiceFailed => "invoice-failed",
            Self::InvoiceUnreadable => "invoice-unreadable",
            Self::InvoiceUnrecorded => "invoice-unrecorded",
            Self::LiquidityFeeOverLimit { .. } => "liquidity-fee-over-limit",
            Self::LiquidityRequestFailed => "liquidity-request-failed",
            Self::LspUnavailable => "lsp-unavailable",
            Self::LnurlAmountOutsideSendable { .. } => "amount-outside-sendable",
            Self::LnurlBip353 => "bip353-unsupported",
            Self::LnurlInvalidAnswer => "lnurl-invalid-answer",
            Self::LnurlInvoiceRefused => "lnurl-invoice-refused",
            Self::LnurlRedirect => "lnurl-redirect-refused",
            Self::LnurlServiceRefused => "lnurl-service-refused",
            Self::LnurlTimedOut => "lnurl-timed-out",
            Self::LnurlUnreachable { .. } => "lnurl-unreachable",
            Self::MethodUnsupported { .. } => "method-unsupported",
            Self::MultipleChannels { .. } => "multiple-channels",
            Self::NoChannel => "no-channel",
            Self::NoChannelToClose => "no-channel-to-close",
            Self::NoQuotes => "no-quotes",
            Self::NoSnapshot { .. } => "no-snapshot",
            Self::NoUsableChannel => "no-usable-channel",
            Self::NothingToSend => "nothing-to-send",
            Self::OnchainAmountOverMaximum { .. } => "amount-over-maximum",
            Self::OnchainOnly => "onchain-only",
            Self::OnchainPaymentBusy => "onchain-payment-busy",
            Self::OnchainPaymentDuplicate { .. } => "onchain-payment-duplicate",
            Self::OnchainPaymentExists { .. } => "onchain-payment-exists",
            Self::OnchainPaymentIdConflict { .. } => "onchain-payment-id-conflict",
            Self::OnchainPaymentNotBumpable { .. } => "onchain-payment-not-bumpable",
            Self::OnchainPaymentNotConfirming { .. } => "onchain-payment-not-confirming",
            Self::OnchainSendFailed => "onchain-send-failed",
            Self::OtherInvoiceSent { .. } => "other-invoice-sent",
            Self::OtherNetwork { .. } => "other-network",
            Self::OwnInvoice => "own-invoice",
            Self::ParserContract => "parser-contract",
            Self::PaymentExists { .. } => "payment-exists",
            Self::PaymentsUnreadable => "payments-unreadable",
            Self::PeerDisconnected => "peer-disconnected",
            Self::RecordFailed => "record-failed",
            Self::RecoveryBroadcastAmbiguous { .. } => "recovery-broadcast-unknown",
            Self::RecoveryBroadcastRefused { .. } => "recovery-broadcast-refused",
            Self::RecoveryChainUnavailable => "recovery-chain-unavailable",
            Self::RecoveryFailed => "recovery-failed",
            Self::RecoveryFeeRateBelowFloor => "recovery-fee-rate-below-floor",
            Self::RecoveryFeeRateOverLimit { .. } => "recovery-fee-rate-over-limit",
            Self::RecoveryUnrecorded { .. } => "recovery-unrecorded",
            Self::RequiredParameter => "required-parameter",
            Self::SendAllAmountGiven => "all-to-fixed-amount",
            Self::SendAllBelowMinimum { .. } => "below-payee-minimum",
            Self::SendAllInsufficientForFee { .. } => "insufficient-for-fee",
            Self::SendAllNoWholeSat { .. } => "no-whole-satoshi",
            Self::SendAllNothing => "nothing-to-send-over-lightning",
            Self::SendRefused | Self::SendRefusedOverLimit { .. } => "send-refused",
            Self::SpliceOutRefused => "splice-out-refused",
            Self::SpliceStarting { .. } => "splice-starting",
            Self::SpliceUnlocked { .. } => "splice-unlocked",
            Self::Stopping => "stopping",
            Self::StoreFreshnessUnproven => "store-freshness-unproven",
            Self::ToSelfDelayTooHigh { .. } => "to-self-delay-too-high",
            Self::ZeroAmount => "zero-amount",
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one arm per problem type, each with its own text"
    )]
    fn title(&self) -> &'static str {
        match self {
            Self::ActivityUnreadable => "The activity feed cannot be read",
            Self::AddressFailed => "Generating an address failed",
            Self::AmountBelowDust { .. } => "The amount is below the address's dust limit",
            Self::AmountGiven => "The invoice names its own amount",
            Self::AmountMissing => "The invoice names no amount",
            Self::AmountNotWholeSatoshis => "The amount is not a whole number of satoshis",
            Self::AmountOutsideSizes { .. } => "The LSP does not serve this amount",
            Self::AmountOverLimit { .. } => {
                "The amount is over what this wallet can send in one payment now"
            }
            Self::Bolt12Unsupported => "The payment is a BOLT 12 offer",
            Self::BumpFeeRateTooLow { .. } => "The bump fee rate is below the replacement minimum",
            Self::BumpInProgress { .. } => {
                "A splice or fee bump is already in progress on the channel"
            }
            Self::BumpInsufficientFunds { .. } => {
                "Insufficient funds to bump the send at this fee rate"
            }
            Self::BumpRefused => "The node refused the fee bump",
            Self::ChannelAlreadyClosing => "The channel is already closing",
            Self::ChannelBusy => "The channel is busy",
            Self::ChannelCloseFailed => "Closing the channel failed",
            Self::ChannelUnusable { .. } => "The channel with the LSP is not usable",
            Self::ClaimInProgress => "A payment to this invoice is being claimed",
            Self::ClockBeforeEpoch => "The clock is before the Unix epoch",
            Self::CloseUnresolved => "A closed channel is still settling",
            Self::DescriptionTooLong => "The description does not fit in an invoice",
            Self::DirectSendRefused => "The node refused the direct on-chain send",
            Self::EventsEnded => "The wallet's events have ended",
            Self::ExpiryTooLong { .. } => "The invoice would outlast the LSP's quotes",
            Self::FailStopped => "The node stopped after a write it cannot confirm",
            Self::FeeEstimateFailed => "Estimating the routing fee failed",
            Self::FeeRateBelowEstimate { .. } => "The fee rate is below the estimate",
            Self::FeeRateOverLimit { .. } | Self::RecoveryFeeRateOverLimit { .. } => {
                "The on-chain fee rate is over the limit"
            }
            Self::InvoiceExpired => "The invoice has expired",
            Self::InvoiceFailed => "Making the invoice failed",
            Self::InvoiceUnreadable => "The invoice's record cannot be read",
            Self::InvoiceUnrecorded => "The invoice was made but not recorded",
            Self::LiquidityFeeOverLimit { .. } => "The LSP's fee is over the limit",
            Self::LiquidityRequestFailed => "Buying liquidity from the LSP failed",
            Self::LspUnavailable => "The LSP is not reachable",
            Self::LnurlAmountOutsideSendable { .. } => "The service does not take this amount",
            Self::LnurlBip353 => "BIP 353 names are not supported yet",
            Self::LnurlInvalidAnswer => "The service's answer is not one the wallet can pay",
            Self::LnurlInvoiceRefused => "The service's invoice is not the one asked for",
            Self::LnurlRedirect => "The service redirects",
            Self::LnurlServiceRefused => "The service refused",
            Self::LnurlTimedOut => "The service did not answer in time",
            Self::LnurlUnreachable { .. } => "The service cannot be reached",
            Self::MethodUnsupported { .. } => {
                "The payment is by a method the wallet does not support"
            }
            Self::MultipleChannels { .. } => "The wallet has more than one channel",
            Self::NoChannel => "The wallet has no channel yet",
            Self::NoChannelToClose => "The wallet has no channel to close",
            Self::NoQuotes => "The LSP sells no liquidity for now",
            Self::NoSnapshot { .. } => "No route without a snapshot of the network",
            Self::NoUsableChannel => "No channel is usable to send over now",
            Self::NothingToSend => "Nothing can be sent on chain at this fee rate",
            Self::OnchainAmountOverMaximum { .. } => {
                "The amount is over what this wallet can send on chain at this fee rate"
            }
            Self::OnchainOnly => "The payment is on chain only",
            Self::OnchainPaymentBusy => "The on-chain send's record is busy",
            Self::OnchainPaymentDuplicate { .. } => {
                "Another send to this address and amount may still confirm"
            }
            Self::OnchainPaymentExists { .. } => "A send on chain under this id already exists",
            Self::OnchainPaymentIdConflict { .. } => {
                "This id belongs to a different on-chain send request"
            }
            Self::OnchainPaymentNotBumpable { .. } => "The on-chain send cannot be fee-bumped",
            Self::OnchainPaymentNotConfirming { .. } => "The on-chain send is not confirming",
            Self::OnchainSendFailed => "Making or reading the on-chain send failed",
            Self::OtherInvoiceSent { .. } => {
                "The text names another invoice whose send is pending or succeeded"
            }
            Self::OtherNetwork { .. } => "The payment is of another network",
            Self::OwnInvoice => "The invoice is the wallet's own",
            Self::ParserContract => "The wallet's payment parser broke its contract",
            Self::PaymentExists { .. } => "A send to this invoice is pending or succeeded",
            Self::PaymentsUnreadable => "The node's payments cannot be read",
            Self::PeerDisconnected => "The LSP is offline",
            Self::RecordFailed => "A record of the wallet's cannot be read or written",
            Self::RecoveryBroadcastAmbiguous { .. } => "Whether the sweep was broadcast is unknown",
            Self::RecoveryBroadcastRefused { .. } => "The chain source refused the sweep",
            Self::RecoveryChainUnavailable => "The chain source could not be scanned",
            Self::RecoveryFailed => "The recovery failed",
            Self::RecoveryFeeRateBelowFloor => "The fee rate is below the relay floor",
            Self::RecoveryUnrecorded { .. } => "The sweep was broadcast but not yet recorded",
            Self::RequiredParameter => "The URI requires a parameter the wallet does not implement",
            Self::SendAllAmountGiven => "An invoice with an amount cannot take `all`",
            Self::SendAllBelowMinimum { .. } => "Everything is under the payee's minimum",
            Self::SendAllInsufficientForFee { .. } => "The fee limit leaves nothing to send",
            Self::SendAllNoWholeSat { .. } => "The payee takes no whole number of satoshis",
            Self::SendAllNothing => "There is nothing to send",
            Self::SendRefused | Self::SendRefusedOverLimit { .. } => "The node refused the send",
            Self::SpliceOutRefused => "The node refused the splice-out",
            Self::SpliceStarting { .. } => "A splice of the wallet's is starting",
            Self::SpliceUnlocked { .. } => "A splice of the wallet's has not locked",
            Self::Stopping => "The wallet is stopping",
            Self::StoreFreshnessUnproven => "The store's freshness is not proven",
            Self::ToSelfDelayTooHigh { .. } => "The LSP does not allow the wallet's to_self_delay",
            Self::ZeroAmount => "The amount is zero",
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one arm per problem type, each with its own text"
    )]
    fn detail(&self) -> &'static str {
        match self {
            Self::ActivityUnreadable => {
                "A record of the activity feed cannot be read; its causes say which and why."
            }
            Self::AddressFailed => {
                "The node could not generate a new on-chain address; its causes say why."
            }
            Self::AmountBelowDust { .. } => {
                "Send at least `limit_msat`, the smallest output this address can carry."
            }
            Self::AmountGiven => "Leave `amount_msat` out: this invoice names the amount it asks.",
            Self::AmountMissing => "Name the amount to send in `amount_msat`.",
            Self::AmountNotWholeSatoshis => {
                "On-chain amounts must be a whole number of satoshis (a multiple of 1000 msat)."
            }
            Self::AmountOutsideSizes { .. } => {
                "The receive needs inbound liquidity, which the LSP sells for the payments in \
                 `payment_sizes`; receive an amount within them."
            }
            Self::AmountOverLimit { .. } => {
                "It can send at most `limit_msat`, routing fees included. Sends still pending \
                 lower that."
            }
            Self::Bolt12Unsupported => {
                "`bolt11` holds a BOLT 12 offer and no BOLT11 invoice; ask the payee for one."
            }
            Self::BumpFeeRateTooLow { .. } => {
                "A replacement has to pay more than what it replaces; raise `fee_rate_sat_per_kvb` \
                 to at least `min_fee_rate_sat_per_kvb`."
            }
            Self::BumpInProgress { .. } => {
                "Wait for the in-flight splice or bump to finish, then read the send at Location \
                 or retry."
            }
            Self::BumpInsufficientFunds { .. } => {
                "The channel or on-chain wallet cannot cover the extra fee for \
                 `fee_rate_sat_per_kvb`; try a lower fee rate or wait for the transaction to \
                 confirm."
            }
            Self::BumpRefused => {
                "The node could not bump the on-chain send; read the send or retry once the cause \
                 clears."
            }
            Self::ChannelAlreadyClosing => {
                "The close is under way; `channel_closed` on /events reports how it ends."
            }
            Self::ChannelBusy => {
                "The channel has a monitor update or HTLC events still pending; ask again shortly."
            }
            Self::ChannelCloseFailed => "The node could not close the channel; its causes say why.",
            Self::ChannelUnusable { waited: false } => {
                "The channel with the LSP is not usable now; ask again once it is."
            }
            Self::ChannelUnusable { waited: true } => {
                "The channel with the LSP did not come back in time; ask again once it has."
            }
            Self::ClaimInProgress => {
                "The node is claiming a payment to this invoice; read it again once the claim \
                 finishes."
            }
            Self::ClockBeforeEpoch => "Set the system clock right.",
            Self::CloseUnresolved => {
                "A closed channel still has unresolved funds; ask again once they settle."
            }
            Self::DescriptionTooLong => "Shorten the description.",
            Self::DirectSendRefused => {
                "The node could not prepare the direct on-chain send; read the `id` or retry \
                 under the same `id` once the cause clears."
            }
            Self::EventsEnded => {
                "The wallet's event loop has ended, so no event follows; restart the daemon."
            }
            Self::ExpiryTooLong { .. } => {
                "The receive needs inbound liquidity, and the LSP's quotes back an invoice of at \
                 most `longest_expiry_secs`; ask for a shorter `expiry_secs`."
            }
            Self::FailStopped => {
                "A write to the node's payment store, prepared on-chain sends, or the wallet's \
                 lock records has an unknown outcome, so the node refuses every send until the \
                 daemon restarts; its causes say which write. Ask again once the daemon has \
                 restarted."
            }
            Self::FeeEstimateFailed => {
                "The node could not estimate the routing fee; its causes say why."
            }
            Self::FeeRateBelowEstimate { .. } => {
                "`fee_rate_sat_per_kvb` is below the current `estimate_sat_per_kvb`, so the send \
                 may take longer to confirm; raise the rate or set `below_estimate: true`."
            }
            Self::FeeRateOverLimit { .. } => {
                "Network fees are high right now: `estimate_sat_per_kvb` is over your limit of \
                 `limit_sat_per_kvb`. Wait for fees to drop, choose a slower `fee_priority`, name \
                 `fee_rate_sat_per_kvb`, or raise --max-onchain-send-fee-rate-sat-per-vb."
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
            Self::LiquidityFeeOverLimit { .. } => {
                "The LSP asks `fee_msat`, more than `limit_msat`, the most this receive may pay. \
                 Raise the daemon's --max-liquidity-fee-ppm, and --max-liquidity-fee-msat if it \
                 is set, or receive an amount in `payment_sizes` whose fee fits; a fee is always \
                 below the amount."
            }
            Self::LiquidityRequestFailed => {
                "The LSP did not answer, or refused the buy; ask again, or try another amount."
            }
            Self::LspUnavailable => "The wallet cannot reach the LSP; ask again once it can.",
            Self::LnurlAmountOutsideSendable { .. } => {
                "Name an amount from `min_msat` to `max_msat`."
            }
            Self::LnurlBip353 => {
                "Names written with a bitcoin sign are BIP 353 ones; use a Lightning Address or \
                 an LNURL."
            }
            Self::LnurlInvalidAnswer => {
                "Nothing was sent; its causes say what the service answered wrongly."
            }
            Self::LnurlInvoiceRefused => {
                "Nothing was sent; its causes say how the invoice differs from the one asked for."
            }
            Self::LnurlRedirect => {
                "The wallet follows no redirect; give the service's final address or LNURL."
            }
            Self::LnurlServiceRefused => "Nothing was sent; its causes give the service's reason.",
            Self::LnurlTimedOut => "Nothing was sent; ask again later.",
            Self::LnurlUnreachable {
                hint: NameHint::Bip353,
            } => {
                "Nothing was sent; check the address and ask again. The name may be a BIP 353 or \
                 BOLT 12 one, such as at phoenixwallet.me, which is not supported yet."
            }
            Self::LnurlUnreachable {
                hint: NameHint::None,
            } => "Nothing was sent; check the target and ask again later.",
            Self::MethodUnsupported { .. } => {
                "`bolt11` is paid only by `method`, which the wallet does not support; ask the \
                 payee for a BOLT11 invoice."
            }
            Self::MultipleChannels { .. } => "Name the channel to close; /channels lists them.",
            Self::NoChannel => "Receive a payment first: the first receive opens the channel.",
            Self::NoChannelToClose => "There is no open channel; /channels lists them.",
            Self::NoQuotes => {
                "The LSP answered with no quote that can back an invoice; ask again later."
            }
            Self::NoUsableChannel => {
                "The channel to the LSP is offline or not yet open; ask again once it is usable."
            }
            Self::SendAllAmountGiven => "Leave `all` out: this invoice names the amount it asks.",
            Self::SendAllBelowMinimum { .. } => {
                "Everything that can be sent, `available_msat`, is under the payee's minimum, \
                 `min_msat`; `required_balance_msat`, where given, is the balance that reaches it."
            }
            Self::SendAllInsufficientForFee { .. } => {
                "The routing-fee limit, `required_fee_msat`, takes all of `limit_msat`; lower \
                 `max_routing_fee_msat`, or receive more first."
            }
            Self::SendAllNoWholeSat { .. } => {
                "The payee takes no whole number of satoshis from `min_msat` to `max_msat`."
            }
            Self::SendAllNothing => "Under one satoshi can be sent; receive more first.",
            Self::NoSnapshot {
                bound_exceeded: false,
            } => {
                "The wallet could not fetch its first snapshot of the network from its RGS server, \
                 and found no route on the invoice's route hints alone. Ask again once the server \
                 answers; if the hints reach the payee, the fee limit or the channel's balance may \
                 be why."
            }
            Self::NoSnapshot {
                bound_exceeded: true,
            } => {
                "The wallet refused its first snapshot of the network because it is larger than \
                 the wallet accepts, and found no route on the invoice's route hints alone. Check \
                 that the RGS URL names a Rapid Gossip Sync server; asking again will not help \
                 while it serves the same snapshot. If the hints reach the payee, the fee limit or \
                 the channel's balance may be why."
            }
            Self::NothingToSend => {
                "The wallet has no confirmed, unlocked funds that cover a dust-sized output and \
                 its fee at this rate."
            }
            Self::OnchainAmountOverMaximum { .. } => {
                "Send at most `max_msat` at this fee rate, or try a lower fee rate."
            }
            Self::OnchainOnly => {
                "`bolt11` holds an on-chain address and no BOLT11 invoice; send to the address at \
                 /onchain-payments, or ask the payee for an invoice."
            }
            Self::OnchainPaymentBusy => {
                "Another request or event holds this send's record; read the send or retry with \
                 the same `id`."
            }
            Self::OnchainPaymentDuplicate { .. } => {
                "Read the earlier send at the path in Location, or repeat with `send_anyway: true` \
                 to pay again."
            }
            Self::OnchainPaymentExists { .. } => {
                "Read the send at the path in Location; a send that may still pay or has cannot \
                 be retried."
            }
            Self::OnchainPaymentIdConflict { .. } => {
                "Read the earlier send at the path in Location, or use a new `id` for a different \
                 request."
            }
            Self::OnchainPaymentNotBumpable { .. } => {
                "Read the send at the path in Location; it has no active bumpable transaction or \
                 reached its bump limit."
            }
            Self::OnchainPaymentNotConfirming { .. } => {
                "Read the send at the path in Location; only a confirming send can be fee-bumped."
            }
            Self::OnchainSendFailed => {
                "The wallet could not complete the on-chain send operation; read the `id` or \
                 retry under the same `id`."
            }
            Self::OtherInvoiceSent { .. } => {
                "`bolt11` pays the invoice of `payment_hash`, and also names the invoice of \
                 `sent_payment_hash`, which the wallet already sent to, so nothing was sent. Read \
                 that send at the path in Location."
            }
            Self::OtherNetwork { .. } => {
                "What the payment names is not of `wallet_network`, the wallet's network: a BOLT11 \
                 invoice of currency `invoice_currency`, an offer for `offer_chains`, the on-chain \
                 `address`, or a Bark address of `bark_network`. Pay one of the wallet's network."
            }
            Self::OwnInvoice => "Pay an invoice another wallet made.",
            Self::ParserContract => {
                "The parser the wallet pins broke what the wallet relies on; its causes say what. \
                 This is a bug in the wallet."
            }
            Self::PaymentExists { .. } => "Read the send at the path in Location.",
            Self::PaymentsUnreadable => {
                "The node's payment store could not be read; its causes say why."
            }
            Self::PeerDisconnected => {
                "A cooperative close needs the LSP connected; ask again once it is, or force-close \
                 with `mode: force`, which timelocks the funds."
            }
            Self::RecordFailed => {
                "The wallet could not read or write its record of a send; its causes say which."
            }
            Self::RecoveryBroadcastAmbiguous { .. } => {
                "The sweep `txid` is on record and may be in the mempool. Run the recovery again: \
                 it sends the same sweep."
            }
            Self::RecoveryBroadcastRefused { .. } => {
                "The sweep `txid` was not broadcast; its causes say why. It is safe to run the \
                 recovery again."
            }
            Self::RecoveryChainUnavailable => {
                "Nothing was broadcast; its causes say what failed. Run the recovery again."
            }
            Self::RecoveryFailed => "The recovery could not be made; its causes say why.",
            Self::RecoveryFeeRateBelowFloor => {
                "Name a rate with `tender recover --fee-rate` (`fee_rate_sat_per_vb`)."
            }
            Self::RecoveryFeeRateOverLimit { .. } => {
                "The estimate `estimate_sat_per_vb` is over `limit_sat_per_vb`; wait for fees to \
                 fall, raise --max-onchain-send-fee-rate-sat-per-vb, or name a rate with \
                 `tender recover --fee-rate` (`fee_rate_sat_per_vb`)."
            }
            Self::RecoveryUnrecorded { .. } => {
                "The sweep `txid` was broadcast; the next on-chain sync records it. It is safe to \
                 run the recovery again."
            }
            Self::RequiredParameter => {
                "The BIP 321 URI in `bolt11` has a `req-` parameter the wallet does not implement, \
                 which makes it one the wallet must not pay; ask the payee for a BOLT11 invoice."
            }
            Self::SendRefused => {
                "Its causes say why; if no route was found, raising the fee limit may help."
            }
            Self::SendRefusedOverLimit { .. } => {
                "No route was found. The amount with `max_routing_fee_msat` is over `limit_msat`, \
                 the most this wallet can send in one payment now, so a smaller amount may go \
                 through; if not, a higher fee limit may. Sends still pending lower `limit_msat`."
            }
            Self::SpliceOutRefused => {
                "The node could not start the splice-out; read the `id` or retry under the same \
                 `id` once the cause clears."
            }
            Self::SpliceStarting {
                waiter: SpliceWaiter::Bump,
            } => {
                "A purchase of inbound capacity or the start of another splice kept the splice \
                 slot; retry the bump once it finishes."
            }
            Self::SpliceStarting {
                waiter: SpliceWaiter::Close,
            } => {
                "A purchase of inbound capacity or the start of a splice kept the splice slot; \
                 ask again once it finishes, or force-close with `mode: force`."
            }
            Self::SpliceStarting {
                waiter: SpliceWaiter::OnchainSend,
            } => {
                "A purchase of inbound capacity or the start of another splice kept the splice \
                 slot; retry under the same `id` once it finishes."
            }
            Self::SpliceStarting {
                waiter: SpliceWaiter::Receive,
            } => {
                "The receive needs new inbound capacity, and a deposit's splice into the channel \
                 was still starting; ask again, or receive an amount the channel has room for."
            }
            Self::SpliceUnlocked {
                signed: None,
                waiter: SpliceWaiter::Bump | SpliceWaiter::OnchainSend,
            } => {
                "Another splice of the wallet's is still being negotiated; wait for it to confirm \
                 or fail, then retry under the same `id`."
            }
            Self::SpliceUnlocked {
                signed: Some(_),
                waiter: SpliceWaiter::Bump | SpliceWaiter::OnchainSend,
            } => {
                "Another splice `txid` of the wallet's has not locked (`confirmations` so far); \
                 wait for it to confirm or fail, then retry under the same `id`."
            }
            Self::SpliceUnlocked {
                signed: None,
                waiter: SpliceWaiter::Close,
            } => {
                "A splice of the channel is still being negotiated; ask again once it confirms or \
                 fails, or force-close with `mode: force`."
            }
            Self::SpliceUnlocked {
                signed: Some(_),
                waiter: SpliceWaiter::Close,
            } => {
                "The splice `txid` of the channel has not locked (`confirmations` so far); ask \
                 again once it has, or force-close with `mode: force`."
            }
            Self::SpliceUnlocked {
                signed: None,
                waiter: SpliceWaiter::Receive,
            } => {
                "The receive needs new inbound capacity, which the LSP can add only once the \
                 wallet's splice, still being negotiated, locks. Ask again after \
                 `splice_in_confirmed` or `splice_in_failed`, or receive an amount the \
                 channel has room for."
            }
            Self::SpliceUnlocked {
                signed: Some(_),
                waiter: SpliceWaiter::Receive,
            } => {
                "The receive needs new inbound capacity, which the LSP can add only once the \
                 wallet's splice `txid` locks; it has `confirmations` so far. Ask again after \
                 `splice_in_confirmed` or `splice_in_failed`, or receive an amount the \
                 channel has room for."
            }
            Self::Stopping => "The wallet is stopping; ask again once it has started.",
            Self::StoreFreshnessUnproven => {
                "A force-close from a rolled-back store can publish a revoked commitment and lose \
                 the channel balance, so it is refused until the store's freshness is proven. A \
                 cooperative close is still allowed."
            }
            Self::ToSelfDelayTooHigh { .. } => {
                "The receive needs inbound liquidity, and the LSP's quotes allow a to_self_delay \
                 of at most `max_client_to_self_delay_blocks`, below the wallet's \
                 `to_self_delay_blocks`."
            }
            Self::ZeroAmount => "Ask for an amount above zero.",
        }
    }

    /// Its own members; a name here must not be a standard member's, which flatten would repeat.
    #[expect(
        clippy::too_many_lines,
        reason = "one arm per problem type, each with its own structured fields"
    )]
    fn fields(&self) -> Map<String, Value> {
        let fields = match self {
            Self::ActivityUnreadable
            | Self::AddressFailed
            | Self::AmountGiven
            | Self::AmountMissing
            | Self::AmountNotWholeSatoshis
            | Self::Bolt12Unsupported
            | Self::BumpInProgress { .. }
            | Self::BumpRefused
            | Self::ChannelAlreadyClosing
            | Self::ChannelBusy
            | Self::ChannelCloseFailed
            | Self::ChannelUnusable { .. }
            | Self::ClaimInProgress
            | Self::ClockBeforeEpoch
            | Self::CloseUnresolved
            | Self::DescriptionTooLong
            | Self::DirectSendRefused
            | Self::EventsEnded
            | Self::FailStopped
            | Self::FeeEstimateFailed
            | Self::InvoiceExpired
            | Self::InvoiceFailed
            | Self::InvoiceUnreadable
            | Self::InvoiceUnrecorded
            | Self::LiquidityRequestFailed
            | Self::LnurlBip353
            | Self::LnurlInvalidAnswer
            | Self::LnurlInvoiceRefused
            | Self::LnurlRedirect
            | Self::LnurlServiceRefused
            | Self::LnurlTimedOut
            | Self::LnurlUnreachable { .. }
            | Self::LspUnavailable
            | Self::NoChannel
            | Self::NoChannelToClose
            | Self::NoQuotes
            | Self::NoUsableChannel
            | Self::NothingToSend
            | Self::OnchainOnly
            | Self::OnchainPaymentBusy
            | Self::OnchainPaymentExists { .. }
            | Self::OnchainPaymentIdConflict { .. }
            | Self::OnchainPaymentNotBumpable { .. }
            | Self::OnchainSendFailed
            | Self::OwnInvoice
            | Self::ParserContract
            | Self::PaymentExists { .. }
            | Self::PaymentsUnreadable
            | Self::PeerDisconnected
            | Self::RecordFailed
            | Self::RecoveryChainUnavailable
            | Self::RecoveryFailed
            | Self::RecoveryFeeRateBelowFloor
            | Self::RequiredParameter
            | Self::SendAllAmountGiven
            | Self::SendAllNothing
            | Self::SendRefused
            | Self::SpliceOutRefused
            | Self::SpliceStarting { .. }
            | Self::SpliceUnlocked { signed: None, .. }
            | Self::Stopping
            | Self::StoreFreshnessUnproven
            | Self::ZeroAmount => Vec::new(),
            Self::AmountBelowDust { amount, limit } => vec![
                ("amount_msat", msat(Msat::from(*amount))),
                ("limit_msat", msat(Msat::from(*limit))),
            ],
            Self::AmountOutsideSizes { payment_sizes } => {
                vec![("payment_sizes", sizes_value(payment_sizes))]
            }
            Self::AmountOverLimit { limit } => vec![("limit_msat", msat(*limit))],
            Self::LnurlAmountOutsideSendable { amount, min, max } => vec![
                ("amount_msat", msat(*amount)),
                ("min_msat", msat(*min)),
                ("max_msat", msat(*max)),
            ],
            Self::SendAllBelowMinimum {
                available,
                min,
                required_balance,
            } => [
                ("available_msat", msat(*available)),
                ("min_msat", msat(*min)),
            ]
            .into_iter()
            .chain(required_balance.map(|balance| ("required_balance_msat", msat(balance))))
            .collect(),
            Self::SendAllInsufficientForFee {
                limit,
                required_fee,
            } => vec![
                ("limit_msat", msat(*limit)),
                ("required_fee_msat", msat(required_fee.0)),
            ],
            Self::SendAllNoWholeSat { min, max } => {
                vec![("min_msat", msat(*min)), ("max_msat", msat(*max))]
            }
            Self::BumpFeeRateTooLow { fee_rate, min } => vec![
                ("fee_rate_sat_per_kvb", fee_rate.get().into()),
                ("min_fee_rate_sat_per_kvb", min.sat_per_kvb().get().into()),
            ],
            Self::BumpInsufficientFunds { fee_rate } => {
                vec![("fee_rate_sat_per_kvb", fee_rate.get().into())]
            }
            Self::ExpiryTooLong { longest_expiry } => {
                vec![("longest_expiry_secs", longest_expiry.as_secs().into())]
            }
            Self::FeeRateBelowEstimate { estimate, named } => vec![
                ("fee_rate_sat_per_kvb", named.get().into()),
                ("estimate_sat_per_kvb", estimate.sat_per_kvb().get().into()),
            ],
            Self::FeeRateOverLimit { estimate, limit } => vec![
                ("estimate_sat_per_kvb", estimate.sat_per_kvb().get().into()),
                ("limit_sat_per_kvb", SatPerKvb::from(*limit).get().into()),
            ],
            Self::LiquidityFeeOverLimit {
                fee,
                limit,
                payment_sizes,
            } => vec![
                ("fee_msat", msat(*fee)),
                ("limit_msat", msat(*limit)),
                ("payment_sizes", sizes_value(payment_sizes)),
            ],
            Self::MethodUnsupported { method } => vec![("method", method_code(*method).into())],
            Self::MultipleChannels { count } => vec![("count", (*count).into())],
            Self::NoSnapshot { bound_exceeded } => vec![(
                "reason",
                if *bound_exceeded {
                    "bound_exceeded"
                } else {
                    "unavailable"
                }
                .into(),
            )],
            Self::OnchainAmountOverMaximum { max } => {
                vec![("max_msat", msat(Msat::from(*max)))]
            }
            Self::OnchainPaymentDuplicate { existing_id } => {
                vec![("existing_id", existing_id.to_string().into())]
            }
            Self::OnchainPaymentNotConfirming { state, .. } => {
                vec![("state", json!(wire_onchain_state(state)))]
            }
            Self::OtherInvoiceSent {
                payment_hash,
                sent_payment_hash,
            } => vec![
                ("payment_hash", payment_hash.to_string().into()),
                ("sent_payment_hash", sent_payment_hash.to_string().into()),
            ],
            Self::OtherNetwork { found, network } => vec![
                found_field(found),
                ("wallet_network", network.to_string().into()),
            ],
            Self::RecoveryBroadcastAmbiguous { txid }
            | Self::RecoveryBroadcastRefused { txid }
            | Self::RecoveryUnrecorded { txid } => vec![("txid", txid.to_string().into())],
            Self::RecoveryFeeRateOverLimit { estimate, limit } => vec![
                (
                    "estimate_sat_per_vb",
                    estimate.sat_per_vb_ceil().get().into(),
                ),
                ("limit_sat_per_vb", limit.0.get().into()),
            ],
            Self::SendRefusedOverLimit { limit, max_fee } => vec![
                ("limit_msat", msat(*limit)),
                ("max_routing_fee_msat", msat(max_fee.0)),
            ],
            Self::SpliceUnlocked {
                signed:
                    Some(SignedSplice {
                        txid,
                        confirmations,
                    }),
                ..
            } => vec![
                ("txid", txid.to_string().into()),
                ("confirmations", (*confirmations).into()),
            ],
            Self::ToSelfDelayTooHigh { delay, max } => vec![
                ("to_self_delay_blocks", delay.blocks().into()),
                ("max_client_to_self_delay_blocks", (*max).into()),
            ],
        };
        fields
            .into_iter()
            .map(|(name, value)| (name.to_string(), value))
            .collect()
    }

    /// The path of the resource it is about, for its `Location` header.
    fn location(&self) -> Option<String> {
        match self {
            Self::ActivityUnreadable
            | Self::AddressFailed
            | Self::AmountBelowDust { .. }
            | Self::AmountGiven
            | Self::AmountMissing
            | Self::AmountNotWholeSatoshis
            | Self::AmountOutsideSizes { .. }
            | Self::AmountOverLimit { .. }
            | Self::Bolt12Unsupported
            | Self::BumpFeeRateTooLow { .. }
            | Self::BumpInsufficientFunds { .. }
            | Self::BumpRefused
            | Self::ChannelAlreadyClosing
            | Self::ChannelBusy
            | Self::ChannelCloseFailed
            | Self::ChannelUnusable { .. }
            | Self::ClaimInProgress
            | Self::ClockBeforeEpoch
            | Self::CloseUnresolved
            | Self::DescriptionTooLong
            | Self::DirectSendRefused
            | Self::EventsEnded
            | Self::ExpiryTooLong { .. }
            | Self::FailStopped
            | Self::FeeEstimateFailed
            | Self::FeeRateBelowEstimate { .. }
            | Self::FeeRateOverLimit { .. }
            | Self::InvoiceExpired
            | Self::InvoiceFailed
            | Self::InvoiceUnreadable
            | Self::InvoiceUnrecorded
            | Self::LiquidityFeeOverLimit { .. }
            | Self::LiquidityRequestFailed
            | Self::LnurlAmountOutsideSendable { .. }
            | Self::LnurlBip353
            | Self::LnurlInvalidAnswer
            | Self::LnurlInvoiceRefused
            | Self::LnurlRedirect
            | Self::LnurlServiceRefused
            | Self::LnurlTimedOut
            | Self::LnurlUnreachable { .. }
            | Self::LspUnavailable
            | Self::MethodUnsupported { .. }
            | Self::MultipleChannels { .. }
            | Self::NoChannel
            | Self::NoChannelToClose
            | Self::NoQuotes
            | Self::NoSnapshot { .. }
            | Self::NoUsableChannel
            | Self::NothingToSend
            | Self::OnchainAmountOverMaximum { .. }
            | Self::OnchainOnly
            | Self::OnchainPaymentBusy
            | Self::OnchainSendFailed
            | Self::OtherNetwork { .. }
            | Self::OwnInvoice
            | Self::ParserContract
            | Self::PaymentsUnreadable
            | Self::PeerDisconnected
            | Self::RecordFailed
            | Self::RecoveryBroadcastAmbiguous { .. }
            | Self::RecoveryBroadcastRefused { .. }
            | Self::RecoveryChainUnavailable
            | Self::RecoveryFailed
            | Self::RecoveryFeeRateBelowFloor
            | Self::RecoveryFeeRateOverLimit { .. }
            | Self::RecoveryUnrecorded { .. }
            | Self::RequiredParameter
            | Self::SendAllAmountGiven
            | Self::SendAllBelowMinimum { .. }
            | Self::SendAllInsufficientForFee { .. }
            | Self::SendAllNoWholeSat { .. }
            | Self::SendAllNothing
            | Self::SendRefused
            | Self::SendRefusedOverLimit { .. }
            | Self::SpliceOutRefused
            | Self::SpliceStarting { .. }
            | Self::SpliceUnlocked { .. }
            | Self::Stopping
            | Self::StoreFreshnessUnproven
            | Self::ToSelfDelayTooHigh { .. }
            | Self::ZeroAmount => None,
            Self::OnchainPaymentDuplicate { existing_id } => {
                Some(super::onchain_payments::path_of(*existing_id))
            }
            Self::BumpInProgress { id }
            | Self::OnchainPaymentExists { id }
            | Self::OnchainPaymentIdConflict { id }
            | Self::OnchainPaymentNotBumpable { id }
            | Self::OnchainPaymentNotConfirming { id, .. } => {
                Some(super::onchain_payments::path_of(*id))
            }
            Self::OtherInvoiceSent {
                sent_payment_hash, ..
            } => Some(super::payments::path_of(*sent_payment_hash)),
            Self::PaymentExists { payment_hash } => Some(super::payments::path_of(*payment_hash)),
        }
    }
}

/// The member naming what a refused payment found of another network.
fn found_field(found: &Found) -> (&'static str, Value) {
    match found {
        Found::Bark { testnet: false } => ("bark_network", "mainnet".into()),
        Found::Bark { testnet: true } => ("bark_network", "test".into()),
        Found::Bolt11(currency) => ("invoice_currency", currency.to_string().into()),
        Found::Bolt12(chains) => (
            "offer_chains",
            chains
                .iter()
                .map(|chain| Value::from(chain.to_string()))
                .collect(),
        ),
        Found::OnChain(address) => ("address", address.assume_checked_ref().to_string().into()),
    }
}

fn method_code(method: Method) -> &'static str {
    match method {
        Method::Bark => "bark",
        Method::Bip353 => "bip353",
        Method::Cashu => "cashu",
        Method::HumanReadableName => "human-readable-name",
        Method::Lnurl => "lnurl",
    }
}

fn msat(amount: Msat) -> Value {
    amount.0.to_string().into()
}

fn sizes_value(payment_sizes: &BTreeSet<PaymentSizes>) -> Value {
    payment_sizes
        .iter()
        .map(|PaymentSizes { min, max }| json!({"min_msat": msat(*min), "max_msat": msat(*max)}))
        .collect()
}

/// What kind of problem an error answer carries.
#[derive(Clone)]
enum Kind {
    Http(HttpProblem),
    Wallet(WalletProblem, ErrorKind),
}

impl Kind {
    fn status(&self) -> StatusCode {
        match self {
            Self::Http(problem) => problem.status(),
            Self::Wallet(_, kind) => status_for(*kind),
        }
    }

    fn slug(&self) -> &'static str {
        match self {
            Self::Http(problem) => problem.slug(),
            Self::Wallet(problem, _) => problem.slug(),
        }
    }

    fn title(&self) -> &'static str {
        match self {
            Self::Http(problem) => problem.title(),
            Self::Wallet(problem, _) => problem.title(),
        }
    }

    fn detail(&self) -> &'static str {
        match self {
            Self::Http(problem) => problem.detail(),
            Self::Wallet(problem, _) => problem.detail(),
        }
    }

    fn fields(&self) -> Map<String, Value> {
        match self {
            Self::Http(_) => Map::new(),
            Self::Wallet(problem, _) => problem.fields(),
        }
    }

    fn location(&self) -> Option<String> {
        match self {
            Self::Http(_) => None,
            Self::Wallet(problem, _) => problem.location(),
        }
    }
}

enum ProblemNext {
    Cursor(String),
    LastPage,
}

/// An error the API answers with: its kind and every cause it carries.
pub(super) struct Problem {
    kind: Kind,
    causes: Vec<String>,
    /// Present only on page failures after listing succeeded.
    next: Option<Box<ProblemNext>>,
}

impl Problem {
    fn new(kind: Kind, error: Option<&(dyn Error + 'static)>) -> Self {
        Self {
            kind,
            causes: error.map(chain).unwrap_or_default(),
            next: None,
        }
    }

    fn with_next(mut self, next: Option<String>) -> Self {
        self.next = Some(Box::new(
            next.map_or(ProblemNext::LastPage, ProblemNext::Cursor),
        ));
        self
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

    pub(super) fn details(self) -> ProblemDetails {
        let mut fields = self.kind.fields();
        if let Some(next) = self.next {
            let value = match *next {
                ProblemNext::Cursor(cursor) => Value::String(cursor),
                ProblemNext::LastPage => Value::Null,
            };
            fields.insert("next".to_string(), value);
        }
        ProblemDetails {
            kind: format!("{PROBLEM_PREFIX}{}", self.kind.slug()),
            title: self.kind.title().to_string(),
            status: self.kind.status().as_u16(),
            detail: self.kind.detail().to_string(),
            causes: self.causes,
            fields,
        }
    }
}

impl IntoResponse for Problem {
    fn into_response(self) -> Response {
        let status = self.kind.status();
        let location = self.kind.location();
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

impl From<ActivityArithmeticError> for Problem {
    fn from(error: ActivityArithmeticError) -> Self {
        Self::wallet(
            WalletProblem::ActivityUnreadable,
            ErrorKind::Internal,
            &error,
        )
    }
}

impl From<ActivityEntryError> for Problem {
    fn from(error: ActivityEntryError) -> Self {
        Self::wallet(WalletProblem::ActivityUnreadable, error.kind(), &error)
    }
}

impl From<ActivityPageError> for Problem {
    #[expect(clippy::match_same_arms, reason = "arms keep the variants' order")]
    fn from(error: ActivityPageError) -> Self {
        let kind = error.kind();
        let problem = match &error {
            ActivityPageError::CorruptMeta { .. }
            | ActivityPageError::Kv { .. }
            | ActivityPageError::List { .. } => {
                Self::wallet(WalletProblem::ActivityUnreadable, kind, &error)
            }
            ActivityPageError::InvalidCursor { .. } => {
                Self::http_because(HttpProblem::InvalidCursor, &error)
            }
            ActivityPageError::Shutdown { .. } => {
                Self::wallet(WalletProblem::Stopping, kind, &error)
            }
            ActivityPageError::Task { source, .. } if source.is_cancelled() => {
                Self::wallet(WalletProblem::Stopping, kind, &error)
            }
            ActivityPageError::Task { .. } => {
                Self::wallet(WalletProblem::ActivityUnreadable, kind, &error)
            }
        };
        match error.next() {
            None => problem,
            Some(ActivityPageNext::Cursor(cursor)) => problem.with_next(Some(cursor.to_string())),
            Some(ActivityPageNext::LastPage) => problem.with_next(None),
        }
    }
}

impl From<AddressError> for Problem {
    fn from(error: AddressError) -> Self {
        let problem = match &error {
            AddressError::Node(_) => WalletProblem::AddressFailed,
            AddressError::NotRunning(_) | AddressError::Shutdown(_) => WalletProblem::Stopping,
        };
        Self::wallet(problem, error.kind(), &error)
    }
}

impl From<BalanceError> for Problem {
    fn from(error: BalanceError) -> Self {
        let problem = match &error {
            BalanceError::Kv(_) => WalletProblem::RecordFailed,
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
            InvoiceError::ClaimInProgress { .. } => WalletProblem::ClaimInProgress,
            InvoiceError::Clock { .. } => WalletProblem::ClockBeforeEpoch,
            InvoiceError::Kv(_) => WalletProblem::InvoiceUnreadable,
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

impl From<InvoiceEntryError> for Problem {
    fn from(error: InvoiceEntryError) -> Self {
        let problem = match &error {
            InvoiceEntryError::ClaimInProgress { .. } => WalletProblem::ClaimInProgress,
            InvoiceEntryError::CorruptPaymentRecord { .. }
            | InvoiceEntryError::Unrecorded { .. } => WalletProblem::PaymentsUnreadable,
            InvoiceEntryError::CorruptRecord(_)
            | InvoiceEntryError::InvalidKey { .. }
            | InvoiceEntryError::MissingRecord { .. }
            | InvoiceEntryError::UnreadableValue(_) => WalletProblem::InvoiceUnreadable,
        };
        Self::wallet(problem, error.kind(), &error)
    }
}

impl From<InvoicesError> for Problem {
    fn from(error: InvoicesError) -> Self {
        let kind = error.kind();
        let problem = match &error {
            InvoicesError::Clock { .. } => {
                Self::wallet(WalletProblem::ClockBeforeEpoch, kind, &error)
            }
            InvoicesError::InvalidCursor { .. } => {
                Self::http_because(HttpProblem::InvalidCursor, &error)
            }
            InvoicesError::Kv { .. } | InvoicesError::List { .. } => {
                Self::wallet(WalletProblem::InvoiceUnreadable, kind, &error)
            }
            InvoicesError::LookupMismatch { .. } | InvoicesError::Payments { .. } => {
                Self::wallet(WalletProblem::PaymentsUnreadable, kind, &error)
            }
            InvoicesError::NotRunning { .. } | InvoicesError::Shutdown { .. } => {
                Self::wallet(WalletProblem::Stopping, kind, &error)
            }
        };
        match error.next() {
            None => problem,
            Some(PageNext::Cursor(cursor)) => problem.with_next(Some(cursor.to_string())),
            Some(PageNext::LastPage) => problem.with_next(None),
        }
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
                Refusal::AmountOutsideSizes { sizes } => {
                    problem(WalletProblem::AmountOutsideSizes {
                        payment_sizes: sizes.clone(),
                    })
                }
                Refusal::ExpiryTooLong { longest, .. } => problem(WalletProblem::ExpiryTooLong {
                    longest_expiry: *longest,
                }),
                Refusal::FeeOverLimit { fee, limit, sizes } => {
                    problem(WalletProblem::LiquidityFeeOverLimit {
                        fee: *fee,
                        limit: *limit,
                        payment_sizes: sizes.clone(),
                    })
                }
                Refusal::NoQuotes => problem(WalletProblem::NoQuotes),
                Refusal::ToSelfDelayTooHigh { delay, max } => {
                    problem(WalletProblem::ToSelfDelayTooHigh {
                        delay: *delay,
                        max: *max,
                    })
                }
            },
            ReceiveError::Record { .. } => problem(WalletProblem::InvoiceUnrecorded),
            ReceiveError::SpliceStarting { .. } => problem(WalletProblem::SpliceStarting {
                waiter: SpliceWaiter::Receive,
            }),
            ReceiveError::SpliceUnlocked { splice, .. } => problem(WalletProblem::SpliceUnlocked {
                signed: match splice {
                    UnlockedSplice::Negotiating => None,
                    UnlockedSplice::Signed(signed) => Some(*signed),
                },
                waiter: SpliceWaiter::Receive,
            }),
            ReceiveError::Unusable { .. } => {
                problem(WalletProblem::ChannelUnusable { waited: true })
            }
        }
    }
}

impl From<CloseError> for Problem {
    fn from(error: CloseError) -> Self {
        let problem = |kind| Self::wallet(kind, error.kind(), &error);
        match &error {
            CloseError::AlreadyClosing { .. } => problem(WalletProblem::ChannelAlreadyClosing),
            CloseError::ChannelNotFound { .. } => Self::http_because(HttpProblem::NotFound, &error),
            CloseError::FailStopped(_) => problem(WalletProblem::FailStopped),
            CloseError::Failed { .. } => problem(WalletProblem::ChannelCloseFailed),
            CloseError::MonitorUpdatePending { .. } | CloseError::PendingHtlcEvents { .. } => {
                problem(WalletProblem::ChannelBusy)
            }
            CloseError::MultipleChannels { count } => {
                problem(WalletProblem::MultipleChannels { count: *count })
            }
            CloseError::NoChannel => problem(WalletProblem::NoChannelToClose),
            CloseError::PeerDisconnected { .. } => problem(WalletProblem::PeerDisconnected),
            CloseError::Shutdown(_) => problem(WalletProblem::Stopping),
            CloseError::SpliceInProgress { .. } => problem(WalletProblem::SpliceUnlocked {
                signed: None,
                waiter: SpliceWaiter::Close,
            }),
            CloseError::SpliceStarting { .. } => problem(WalletProblem::SpliceStarting {
                waiter: SpliceWaiter::Close,
            }),
            CloseError::SpliceUnlocked { splice, .. } => problem(WalletProblem::SpliceUnlocked {
                signed: match splice {
                    UnlockedSplice::Negotiating => None,
                    UnlockedSplice::Signed(signed) => Some(*signed),
                },
                waiter: SpliceWaiter::Close,
            }),
            CloseError::StoreFreshnessUnproven => problem(WalletProblem::StoreFreshnessUnproven),
        }
    }
}

impl From<RecoverError> for Problem {
    fn from(error: RecoverError) -> Self {
        let problem = |kind| Self::wallet(kind, error.kind(), &error);
        match &error {
            RecoverError::BroadcastAmbiguous { txid, .. } => {
                problem(WalletProblem::RecoveryBroadcastAmbiguous { txid: *txid })
            }
            RecoverError::BroadcastFailed { txid, .. } => {
                problem(WalletProblem::RecoveryBroadcastRefused { txid: *txid })
            }
            RecoverError::ChainQuery { .. } | RecoverError::ScanTimeout { .. } => {
                problem(WalletProblem::RecoveryChainUnavailable)
            }
            RecoverError::ChainSourceNotSupported
            | RecoverError::Client(_)
            | RecoverError::CorruptRecord { .. }
            | RecoverError::Destination(_)
            | RecoverError::OutpointNotSupported { .. }
            | RecoverError::Signing { .. }
            | RecoverError::Store { .. } => problem(WalletProblem::RecoveryFailed),
            RecoverError::FailStopped(_) => problem(WalletProblem::FailStopped),
            RecoverError::FeeRateBelowFloor { .. } => {
                problem(WalletProblem::RecoveryFeeRateBelowFloor)
            }
            RecoverError::FeeRateOverLimit { estimate, limit } => {
                problem(WalletProblem::RecoveryFeeRateOverLimit {
                    estimate: *estimate,
                    limit: *limit,
                })
            }
            RecoverError::Node(_) | RecoverError::Shutdown(_) => problem(WalletProblem::Stopping),
            RecoverError::WalletRecord { txid, .. } => {
                problem(WalletProblem::RecoveryUnrecorded { txid: *txid })
            }
        }
    }
}

impl From<ParseInvoiceError> for Problem {
    fn from(error: ParseInvoiceError) -> Self {
        let problem = |kind| Self::wallet(kind, error.kind(), &error);
        match &error {
            ParseInvoiceError::Clock(_) => problem(WalletProblem::ClockBeforeEpoch),
            ParseInvoiceError::Duplicate { payment_hash, .. } => {
                problem(WalletProblem::PaymentExists {
                    payment_hash: *payment_hash,
                })
            }
            ParseInvoiceError::Scan(scan) => match scan {
                ScanError::Bolt12 { .. } => problem(WalletProblem::Bolt12Unsupported),
                ScanError::Expired { .. } | ScanError::ExpiredByParser { .. } => {
                    problem(WalletProblem::InvoiceExpired)
                }
                ScanError::Inconsistent { .. } => {
                    Self::http_because(HttpProblem::InstructionsInconsistent, &error)
                }
                ScanError::Malformed { .. } => {
                    Self::http_because(HttpProblem::InvoiceUnparseable, &error)
                }
                ScanError::OnChainOnly { .. } => problem(WalletProblem::OnchainOnly),
                ScanError::Parser { .. } => problem(WalletProblem::ParserContract),
                ScanError::RequiredParameter { .. } => problem(WalletProblem::RequiredParameter),
                ScanError::UnsupportedMethod { method, .. } => {
                    problem(WalletProblem::MethodUnsupported { method: *method })
                }
                ScanError::WrongNetwork { found, network, .. } => {
                    problem(WalletProblem::OtherNetwork {
                        found: found.clone(),
                        network: *network,
                    })
                }
            },
            ParseInvoiceError::SentToAnother { pays, sent, .. } => {
                problem(WalletProblem::OtherInvoiceSent {
                    payment_hash: *pays,
                    sent_payment_hash: *sent,
                })
            }
            ParseInvoiceError::Shutdown(_) => problem(WalletProblem::Stopping),
            ParseInvoiceError::Unchecked { source, .. } => problem(pay_problem(source)),
        }
    }
}

impl From<PayError> for Problem {
    fn from(error: PayError) -> Self {
        Self::wallet(pay_problem(&error), error.kind(), &error)
    }
}

fn pay_problem(error: &PayError) -> WalletProblem {
    match error {
        PayError::AmountGiven { .. } => WalletProblem::AmountGiven,
        PayError::AmountMissing { .. } => WalletProblem::AmountMissing,
        PayError::AmountOverLimit { limit, .. } => WalletProblem::AmountOverLimit { limit: *limit },
        PayError::AmountZero { .. } => WalletProblem::ZeroAmount,
        PayError::Duplicate { payment_hash, .. }
        | PayError::DuplicateRaced { payment_hash, .. } => WalletProblem::PaymentExists {
            payment_hash: *payment_hash,
        },
        PayError::Expired { .. } => WalletProblem::InvoiceExpired,
        PayError::FailStopped { .. } => WalletProblem::FailStopped,
        PayError::Kv(_) | PayError::RecordFailed { .. } => WalletProblem::RecordFailed,
        PayError::NoChannel { .. } => WalletProblem::NoChannel,
        PayError::NoSnapshot { source, .. } => WalletProblem::NoSnapshot {
            bound_exceeded: matches!(source, NodeError::GossipUpdateBoundExceeded(_)),
        },
        PayError::NotRunning { .. } | PayError::ReadShutdown { .. } | PayError::Shutdown { .. } => {
            WalletProblem::Stopping
        }
        PayError::OtherNetwork {
            currency, network, ..
        } => WalletProblem::OtherNetwork {
            found: Found::Bolt11(*currency),
            network: *network,
        },
        PayError::OwnInvoice { .. } => WalletProblem::OwnInvoice,
        PayError::Payment { .. } => WalletProblem::PaymentsUnreadable,
        PayError::Send { .. } => WalletProblem::SendRefused,
        PayError::SendOverLimit { limit, max_fee, .. } => WalletProblem::SendRefusedOverLimit {
            limit: *limit,
            max_fee: *max_fee,
        },
        PayError::SentToAnother { pays, sent, .. } => WalletProblem::OtherInvoiceSent {
            payment_hash: *pays,
            sent_payment_hash: *sent,
        },
        PayError::Unusable { .. } => WalletProblem::ChannelUnusable { waited: true },
    }
}

impl From<RoutingFeeError> for Problem {
    fn from(error: RoutingFeeError) -> Self {
        Self::wallet(routing_fee_problem(&error), error.kind(), &error)
    }
}

fn routing_fee_problem(error: &RoutingFeeError) -> WalletProblem {
    match error {
        RoutingFeeError::AmountGiven { .. } => WalletProblem::AmountGiven,
        RoutingFeeError::AmountMissing { .. } => WalletProblem::AmountMissing,
        RoutingFeeError::AmountZero { .. } => WalletProblem::ZeroAmount,
        RoutingFeeError::FailStopped { .. } => WalletProblem::FailStopped,
        RoutingFeeError::NotRunning { .. } | RoutingFeeError::Shutdown { .. } => {
            WalletProblem::Stopping
        }
        RoutingFeeError::OtherNetwork {
            currency, network, ..
        } => WalletProblem::OtherNetwork {
            found: Found::Bolt11(*currency),
            network: *network,
        },
        RoutingFeeError::Unexpected { .. } => WalletProblem::FeeEstimateFailed,
    }
}

fn wire_onchain_state(state: &OnchainSendState) -> OnchainPaymentState {
    match state {
        OnchainSendState::Failed(_) => OnchainPaymentState::Failed,
        OnchainSendState::Negotiating => OnchainPaymentState::Negotiating,
        OnchainSendState::Signed(signed) => match signed.state {
            SignedState::Confirmed { .. } => OnchainPaymentState::Confirmed,
            SignedState::Confirming => OnchainPaymentState::Confirming,
            SignedState::Conflicted => OnchainPaymentState::Conflicted,
        },
    }
}

fn unfinished_problem(source: &tokio::task::JoinError) -> WalletProblem {
    if source.is_panic() {
        WalletProblem::OnchainSendFailed
    } else {
        WalletProblem::Stopping
    }
}

fn settle_problem(source: &SettleError) -> WalletProblem {
    match source {
        SettleError::Activity { .. }
        | SettleError::Broadcast { .. }
        | SettleError::CorruptPrepared { .. }
        | SettleError::Kv(_)
        | SettleError::Prepared { .. } => WalletProblem::RecordFailed,
        SettleError::Ask { source, .. } => unfinished_problem(source),
    }
}

fn problem_for_bump(
    reason: &BumpOnchainReason,
    kind: ErrorKind,
    error: &(dyn Error + 'static),
) -> Problem {
    if matches!(reason, BumpOnchainReason::NotFound) {
        return Problem::http_because(HttpProblem::NotFound, error);
    }
    Problem::wallet(bump_onchain_problem(reason), kind, error)
}

impl From<BumpOnchainError> for Problem {
    fn from(error: BumpOnchainError) -> Self {
        problem_for_bump(error.reason(), error.kind(), &error)
    }
}

fn bump_onchain_problem(reason: &BumpOnchainReason) -> WalletProblem {
    match reason {
        BumpOnchainReason::BumpInProgress { existing } => {
            WalletProblem::BumpInProgress { id: existing.id }
        }
        BumpOnchainReason::CannotBumpDirect { .. } | BumpOnchainReason::CannotBumpSplice { .. } => {
            WalletProblem::BumpRefused
        }
        BumpOnchainReason::ChannelUnusable => WalletProblem::ChannelUnusable { waited: false },
        BumpOnchainReason::CloseUnresolved => WalletProblem::CloseUnresolved,
        BumpOnchainReason::DirectVersionExhausted | BumpOnchainReason::Entropy(_) => {
            WalletProblem::OnchainSendFailed
        }
        BumpOnchainReason::FailStopped(_) => WalletProblem::FailStopped,
        BumpOnchainReason::FeeRateBelowMinimum { min, rate } => WalletProblem::BumpFeeRateTooLow {
            fee_rate: *rate,
            min: *min,
        },
        BumpOnchainReason::InsufficientFunds { rate } => {
            WalletProblem::BumpInsufficientFunds { fee_rate: *rate }
        }
        BumpOnchainReason::Lost(source) | BumpOnchainReason::Unfinished(source) => {
            unfinished_problem(source)
        }
        BumpOnchainReason::NotBumpable { existing } => {
            WalletProblem::OnchainPaymentNotBumpable { id: existing.id }
        }
        BumpOnchainReason::NotConfirming { existing } => {
            WalletProblem::OnchainPaymentNotConfirming {
                id: existing.id,
                state: Box::new(existing.state),
            }
        }
        BumpOnchainReason::NotFound => unreachable!("handled before wallet problem mapping"),
        BumpOnchainReason::Offline => WalletProblem::LspUnavailable,
        BumpOnchainReason::SignedUnrecorded(_) | BumpOnchainReason::Unrecorded(_) => {
            WalletProblem::RecordFailed
        }
        BumpOnchainReason::SlotTaken { .. } => WalletProblem::SpliceStarting {
            waiter: SpliceWaiter::Bump,
        },
        BumpOnchainReason::StateUnknown { .. } => WalletProblem::OnchainPaymentBusy,
        BumpOnchainReason::Unread(source) | BumpOnchainReason::Unsettled { source, .. } => {
            settle_problem(source)
        }
    }
}

impl From<OnchainSendError> for Problem {
    fn from(error: OnchainSendError) -> Self {
        Self::wallet(onchain_send_problem(error.reason()), error.kind(), &error)
    }
}

/// A preflight's refusal, which has no send id.
impl From<OnchainSendReason> for Problem {
    fn from(reason: OnchainSendReason) -> Self {
        Self::wallet(onchain_send_problem(&reason), reason.kind(), &reason)
    }
}

fn onchain_send_problem(reason: &OnchainSendReason) -> WalletProblem {
    match reason {
        OnchainSendReason::BuiltUnrecorded(_)
        | OnchainSendReason::SignedUnrecorded(_)
        | OnchainSendReason::Unrecorded(_) => WalletProblem::RecordFailed,
        OnchainSendReason::CannotSendDirect { .. } | OnchainSendReason::DirectRefused { .. } => {
            WalletProblem::DirectSendRefused
        }
        OnchainSendReason::CannotSplice { .. } | OnchainSendReason::SpliceRefused { .. } => {
            WalletProblem::SpliceOutRefused
        }
        OnchainSendReason::Decide(source)
        | OnchainSendReason::Lost(source)
        | OnchainSendReason::Unfinished(source) => unfinished_problem(source),
        OnchainSendReason::DirectVersionExhausted | OnchainSendReason::Entropy(_) => {
            WalletProblem::OnchainSendFailed
        }
        OnchainSendReason::DuplicateInFlight { existing } => {
            WalletProblem::OnchainPaymentDuplicate {
                existing_id: existing.id,
            }
        }
        OnchainSendReason::FailStopped(_) => WalletProblem::FailStopped,
        OnchainSendReason::Offline
        | OnchainSendReason::Refused(OnchainRefused::ChannelUnusable) => {
            WalletProblem::ChannelUnusable { waited: false }
        }
        OnchainSendReason::OtherNetwork {
            address, network, ..
        } => WalletProblem::OtherNetwork {
            found: Found::OnChain((**address).clone()),
            network: *network,
        },
        OnchainSendReason::OtherRequest { existing } => {
            WalletProblem::OnchainPaymentIdConflict { id: existing.id }
        }
        OnchainSendReason::Rate(RateRefused::BelowEstimate { named, estimate }) => {
            WalletProblem::FeeRateBelowEstimate {
                estimate: *estimate,
                named: *named,
            }
        }
        OnchainSendReason::Rate(RateRefused::OverLimit { estimate, limit }) => {
            WalletProblem::FeeRateOverLimit {
                estimate: *estimate,
                limit: *limit,
            }
        }
        OnchainSendReason::Refused(OnchainRefused::BelowDust { amount, limit }) => {
            WalletProblem::AmountBelowDust {
                amount: *amount,
                limit: *limit,
            }
        }
        OnchainSendReason::Refused(OnchainRefused::CloseUnresolved) => {
            WalletProblem::CloseUnresolved
        }
        OnchainSendReason::Refused(
            OnchainRefused::NoSpendableCoin { .. } | OnchainRefused::NothingToSend { .. },
        ) => WalletProblem::NothingToSend,
        OnchainSendReason::Refused(OnchainRefused::OverMaximum { max, .. }) => {
            WalletProblem::OnchainAmountOverMaximum { max: *max }
        }
        OnchainSendReason::Refused(OnchainRefused::SpliceUnlocked(splice)) => {
            WalletProblem::SpliceUnlocked {
                signed: match splice {
                    UnlockedSplice::Negotiating => None,
                    UnlockedSplice::Signed(signed) => Some(*signed),
                },
                waiter: SpliceWaiter::OnchainSend,
            }
        }
        OnchainSendReason::SlotTaken { .. } => WalletProblem::SpliceStarting {
            waiter: SpliceWaiter::OnchainSend,
        },
        OnchainSendReason::StateUnknown { .. } => WalletProblem::OnchainPaymentBusy,
        OnchainSendReason::Underway { existing } => {
            WalletProblem::OnchainPaymentExists { id: existing.id }
        }
        OnchainSendReason::Unread(source) | OnchainSendReason::Unsettled { source, .. } => {
            settle_problem(source)
        }
    }
}

impl From<LnurlError> for Problem {
    fn from(error: LnurlError) -> Self {
        let problem = match &error {
            LnurlError::Amount(outside) => WalletProblem::LnurlAmountOutsideSendable {
                amount: outside.amount,
                min: outside.min,
                max: outside.max,
            },
            LnurlError::BodyTooLarge { .. }
            | LnurlError::InvalidResponse { .. }
            | LnurlError::Params { .. }
            | LnurlError::Url { .. } => WalletProblem::LnurlInvalidAnswer,
            LnurlError::Clock { .. } => WalletProblem::ClockBeforeEpoch,
            LnurlError::Http { hint, .. } | LnurlError::HttpStatus { hint, .. } => {
                WalletProblem::LnurlUnreachable { hint: *hint }
            }
            LnurlError::Invoice { .. } => WalletProblem::LnurlInvoiceRefused,
            LnurlError::RedirectRefused { .. } => WalletProblem::LnurlRedirect,
            LnurlError::ServiceRefused { .. } => WalletProblem::LnurlServiceRefused,
            LnurlError::Shutdown(_) => WalletProblem::Stopping,
            LnurlError::TimedOut { .. } => WalletProblem::LnurlTimedOut,
        };
        let mut answer = Self::wallet(problem, error.kind(), &error);
        // The transport error's own cause can name the address connected to.
        if let LnurlError::Http { source, .. } = &error {
            eprintln!("tenderd: warning: {}", chain(&error).join(": "));
            answer.causes = vec![error.to_string(), source.to_string()];
        }
        answer
    }
}

impl From<LnurlSendError> for Problem {
    fn from(error: LnurlSendError) -> Self {
        let kind = error.kind();
        match error {
            LnurlSendError::Lnurl(error) => error.into(),
            LnurlSendError::NoUsableChannel => {
                Self::wallet(WalletProblem::NoUsableChannel, kind, &error)
            }
            LnurlSendError::SendAll(ref source) => {
                Self::wallet(send_all_problem(source), kind, &error)
            }
        }
    }
}

impl From<Bolt11SendAllError> for Problem {
    fn from(error: Bolt11SendAllError) -> Self {
        let kind = error.kind();
        match error {
            Bolt11SendAllError::AmountGiven { .. } => {
                Self::wallet(WalletProblem::SendAllAmountGiven, kind, &error)
            }
            Bolt11SendAllError::NoUsableChannel { .. } => {
                Self::wallet(WalletProblem::NoUsableChannel, kind, &error)
            }
            Bolt11SendAllError::Refused(refused) => refused.into(),
            Bolt11SendAllError::SendAll { ref source, .. } => {
                Self::wallet(send_all_problem(source), kind, &error)
            }
        }
    }
}

fn send_all_problem(error: &SendAllError) -> WalletProblem {
    match *error {
        SendAllError::BelowMinimum {
            available,
            min,
            required_balance,
        } => WalletProblem::SendAllBelowMinimum {
            available,
            min,
            required_balance,
        },
        SendAllError::InsufficientForFee {
            limit,
            required_fee,
        } => WalletProblem::SendAllInsufficientForFee {
            limit,
            required_fee,
        },
        SendAllError::NoWholeSatInRange { min, max } => {
            WalletProblem::SendAllNoWholeSat { min, max }
        }
        SendAllError::NothingToSend => WalletProblem::SendAllNothing,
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
    use tender_node::bitcoin::constants::ChainHash;
    use tender_node::{InvoiceCurrency, InvoiceCursor, NodeError, SendState};

    use super::*;

    const HASH: PaymentHash = PaymentHash([7; 32]);
    const SENT: PaymentHash = PaymentHash([9; 32]);

    /// `bitcoin:?lightning=<HASH>&lightning=<SENT>`, regtest invoices issued at `issued` since
    /// the Unix epoch and expiring an hour later.
    fn two_invoices(issued: Duration) -> String {
        use tender_ldk_engine::bitcoin::secp256k1::{Secp256k1, SecretKey};
        use tender_ldk_engine::lightning_invoice::{Currency, InvoiceBuilder};
        use tender_ldk_engine::lightning_types::payment::PaymentSecret;

        let secp = Secp256k1::new();
        let key = SecretKey::from_slice(&[0x42; 32]).unwrap();
        let invoice = |payment_hash| {
            InvoiceBuilder::new(Currency::Regtest)
                .description("coffee".to_string())
                .payment_hash(payment_hash)
                .payment_secret(PaymentSecret([8; 32]))
                .duration_since_epoch(issued)
                .expiry_time(Duration::from_secs(3_600))
                .min_final_cltv_expiry_delta(144)
                .amount_milli_satoshis(1_000_000)
                .build_signed(|digest| secp.sign_ecdsa_recoverable(digest, &key))
                .unwrap()
        };
        format!(
            "bitcoin:?lightning={}&lightning={}",
            invoice(HASH),
            invoice(SENT)
        )
    }

    /// [`two_invoices`], scanned once both expired.
    fn expired() -> ScanError {
        let issued = Duration::from_hours(500_000);
        tender_core::scan::scan(
            &two_invoices(issued),
            Network::Regtest,
            issued + Duration::from_hours(2),
        )
        .unwrap_err()
    }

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

    fn panicked() -> tokio::task::JoinError {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            tokio::spawn(async { panic!("a read task's panic") })
                .await
                .unwrap_err()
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
    fn an_address_failure_is_internal_and_a_stopping_node_is_stopping() {
        let failed = Problem::from(AddressError::Node(NodeError::WalletOperationFailed)).details();
        assert_eq!(failed.status, 500);
        assert_eq!(failed.kind, "/problems/address-failed");
        for error in [
            AddressError::NotRunning(NodeError::NotRunning),
            AddressError::Shutdown(cancelled()),
        ] {
            let stopping = Problem::from(error).details();
            assert_eq!(stopping.status, 503);
            assert_eq!(stopping.kind, "/problems/stopping");
        }
    }

    #[test]
    fn a_balance_cut_short_by_the_runtime_is_the_wallet_stopping() {
        let problem = Problem::from(BalanceError::Shutdown(cancelled()));
        assert_eq!(problem.details().kind, "/problems/stopping");

        let kv_details = Problem::from(BalanceError::Kv(tender_node::KvError::Io {
            operation: Box::new(tender_node::KvOperation::List {
                primary: "tender".to_string(),
                secondary: "splice_ins".to_string(),
            }),
            source: std::io::Error::other("disk"),
        }))
        .details();
        assert_eq!(kv_details.status, 500);
        assert_eq!(kv_details.kind, "/problems/record-failed");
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
    fn a_to_self_delay_over_every_quote_names_ours_and_the_lsps_max() {
        let details = refused(Refusal::ToSelfDelayTooHigh {
            delay: ToSelfDelay::default(),
            max: 720,
        });
        assert_eq!(details.status, 422);
        assert_eq!(details.kind, "/problems/to-self-delay-too-high");
        assert_eq!(
            Value::from(details.fields),
            json!({
                "to_self_delay_blocks": 1_440,
                "max_client_to_self_delay_blocks": 720,
            })
        );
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
    fn a_receive_waiting_for_our_splice_is_a_conflict_naming_it_once_signed() {
        let refused = |splice| {
            Problem::from(ReceiveError::SpliceUnlocked {
                amount: Msat(1),
                splice,
            })
            .details()
        };
        let negotiating = refused(UnlockedSplice::Negotiating);
        assert_eq!(negotiating.status, 409);
        assert_eq!(negotiating.kind, "/problems/splice-unlocked");
        assert_eq!(Value::from(negotiating.fields), json!({}));

        let signed = refused(UnlockedSplice::Signed(SignedSplice {
            txid: "ab".repeat(32).parse().unwrap(),
            confirmations: 2,
        }));
        assert_eq!(signed.status, 409);
        assert_eq!(signed.kind, "/problems/splice-unlocked");
        assert_eq!(
            Value::from(signed.fields),
            json!({ "txid": "ab".repeat(32), "confirmations": 2 })
        );
    }

    #[test]
    fn a_receive_that_gave_up_on_a_starting_splice_is_temporary() {
        let starting = Problem::from(ReceiveError::SpliceStarting {
            amount: Msat(1),
            waited: Duration::from_secs(10),
        })
        .details();
        assert_eq!(starting.status, 503);
        assert_eq!(starting.kind, "/problems/splice-starting");
    }

    /// The `Location` header of `problem`'s answer, once it is a 409.
    fn location(problem: Problem) -> Option<String> {
        let response = problem.into_response();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        response
            .headers()
            .get(LOCATION)
            .map(|value| value.to_str().unwrap().to_string())
    }

    #[test]
    fn a_problem_with_no_resource_of_its_own_has_no_location() {
        let response = Problem::from(ReceiveError::AmountZero).into_response();
        assert!(response.headers().get(LOCATION).is_none());
    }

    #[test]
    fn a_recovery_error_says_its_status_and_the_sweep_it_concerns() {
        let txid: Txid = "ab".repeat(32).parse().unwrap();
        let timed_out = || tender_node::ChainRequestError::TimedOut {
            waited: Duration::from_secs(10),
        };
        let limit = MaxOnchainSendFeeRate::default();
        let named = serde_json::json!({"txid": "ab".repeat(32)});
        for (error, status, slug, fields) in [
            (
                RecoverError::BroadcastAmbiguous {
                    txid,
                    source: timed_out(),
                },
                503,
                "recovery-broadcast-unknown",
                named.clone(),
            ),
            (
                RecoverError::BroadcastFailed {
                    txid,
                    source: timed_out(),
                },
                503,
                "recovery-broadcast-refused",
                named.clone(),
            ),
            (
                RecoverError::WalletRecord {
                    txid,
                    source: NodeError::PersistenceFailed,
                },
                503,
                "recovery-unrecorded",
                named,
            ),
            (
                RecoverError::ScanTimeout {
                    waited: Duration::from_secs(600),
                },
                503,
                "recovery-chain-unavailable",
                serde_json::json!({}),
            ),
            (
                RecoverError::FeeRateOverLimit {
                    estimate: FeeRate::from_sat_per_kwu(5_000),
                    limit,
                },
                422,
                "recovery-fee-rate-over-limit",
                serde_json::json!({"estimate_sat_per_vb": 20, "limit_sat_per_vb": 15}),
            ),
            (
                RecoverError::ChainSourceNotSupported,
                500,
                "recovery-failed",
                serde_json::json!({}),
            ),
        ] {
            let details = Problem::from(error).details();
            assert_eq!(
                (details.status, details.kind, Value::Object(details.fields)),
                (status, format!("/problems/{slug}"), fields),
                "{slug}"
            );
        }
    }

    #[test]
    fn a_send_already_made_is_a_conflict_pointing_at_it() {
        let hash = tender_node::PaymentHash([7; 32]);
        let path = format!("/payments/{}", "07".repeat(32));
        let found = Problem::from(PayError::Duplicate {
            payment_hash: hash,
            state: tender_node::SendState::Pending,
        });
        assert_eq!(location(found), Some(path.clone()));
        let raced = Problem::from(PayError::DuplicateRaced {
            payment_hash: hash,
            max_fee: tender_core::fee_limit::MaxRoutingFee(Msat(1)),
            source: NodeError::DuplicatePayment,
        });
        assert_eq!(location(raced), Some(path));
    }

    #[test]
    fn a_text_retried_after_expiry_answers_the_send_it_repeats() {
        let hash = tender_node::PaymentHash([7; 32]);
        let duplicate = |state| ParseInvoiceError::Duplicate {
            payment_hash: hash,
            state,
            expired: Box::new(expired()),
        };
        assert_eq!(
            location(Problem::from(duplicate(
                tender_node::SendState::Succeeded { fee: None }
            ))),
            Some(format!("/payments/{}", "07".repeat(32)))
        );
        let causes = chain(&duplicate(tender_node::SendState::Pending));
        let text = two_invoices(Duration::from_hours(500_000));
        assert!(
            causes.iter().any(|cause| cause.contains(&text)),
            "{causes:?}"
        );
        let details = Problem::from(duplicate(tender_node::SendState::Pending)).details();
        assert_eq!(
            (details.status, details.kind.as_str(), details.causes),
            (409, "/problems/payment-exists", causes)
        );

        // LDK Node's `Node::payment_record` checks no running state and fails as `PersistenceFailed`
        // or `CorruptPaymentRecord` (`4cd3712` `src/lib.rs:3521-3527`, `src/data_store.rs:28-55`).
        let unchecked = ParseInvoiceError::Unchecked {
            expired: expired(),
            source: Box::new(PayError::Payment {
                payment_hash: hash,
                source: NodeError::PersistenceFailed,
            }),
        };
        let details = Problem::from(unchecked).details();
        assert_eq!(
            (details.status, details.kind.as_str(), details.causes),
            (
                500,
                "/problems/payments-unreadable",
                vec![
                    format!(
                        "{}, and reading whether the wallet sent to an invoice it names failed",
                        expired()
                    ),
                    format!("reading payment {}", "07".repeat(32)),
                    "Failed to persist data.".to_string(),
                ]
            )
        );
    }

    fn fail_stopped() -> PayError {
        PayError::FailStopped {
            payment_hash: HASH,
            stop: Box::new(tender_node::FailStop {
                operation: tender_ldk_engine::FailStopOperation::ReserveWrite,
                record: tender_ldk_engine::FailStopRecord::Payment(
                    tender_ldk_engine::lightning::ln::channelmanager::PaymentId(HASH.0),
                ),
                cause: tender_ldk_engine::FailStopCause::Io {
                    kind: tender_ldk_engine::lightning::io::ErrorKind::Other,
                    message: "disk".to_string(),
                },
            }),
        }
    }

    #[test]
    fn a_fail_stopped_send_is_unavailable_and_names_the_write_and_its_cause() {
        let details = Problem::from(fail_stopped()).details();
        assert_eq!(
            (details.status, details.kind.as_str(), details.causes),
            (
                503,
                "/problems/fail-stopped",
                vec![
                    format!("sending payment {HASH}"),
                    format!(
                        "the node stopped: its reservation write for payment {} has an unknown \
                         outcome",
                        "07".repeat(32)
                    ),
                    "disk (Other)".to_string(),
                ]
            )
        );
    }

    #[test]
    fn an_expired_text_on_a_fail_stopped_node_is_unavailable_not_a_conflict() {
        let unchecked = ParseInvoiceError::Unchecked {
            expired: expired(),
            source: Box::new(fail_stopped()),
        };
        let details = Problem::from(unchecked).details();
        assert_eq!(
            (details.status, details.kind.as_str()),
            (503, "/problems/fail-stopped")
        );
    }

    #[test]
    fn every_close_error_maps_to_its_status_and_type() {
        use tender_node::bitcoin::hashes::Hash as _;

        let channel_id = tender_node::ChannelId([0xcc; 32]);
        let counterparty: tender_node::bitcoin::secp256k1::PublicKey =
            "02eec7245d6b7d2ccb30380bfbe2a3648cd7a942653f5aa340edcea1f283686619"
                .parse()
                .unwrap();
        let PayError::FailStopped { stop, .. } = fail_stopped() else {
            unreachable!("fail_stopped builds that variant")
        };
        let signed = SignedSplice {
            txid: Txid::from_byte_array([0xab; 32]),
            confirmations: 2,
        };
        for (error, status, slug) in [
            (
                CloseError::AlreadyClosing { channel_id },
                409,
                "channel-already-closing",
            ),
            (CloseError::ChannelNotFound { channel_id }, 404, "not-found"),
            (CloseError::FailStopped(stop), 503, "fail-stopped"),
            (
                CloseError::Failed {
                    channel_id,
                    source: tender_node::CloseChannelError::Other("refused".to_string()),
                },
                500,
                "channel-close-failed",
            ),
            (
                CloseError::MonitorUpdatePending { channel_id },
                503,
                "channel-busy",
            ),
            (
                CloseError::MultipleChannels { count: 2 },
                409,
                "multiple-channels",
            ),
            (CloseError::NoChannel, 409, "no-channel-to-close"),
            (
                CloseError::PeerDisconnected {
                    channel_id,
                    counterparty,
                },
                503,
                "peer-disconnected",
            ),
            (
                CloseError::PendingHtlcEvents { channel_id },
                503,
                "channel-busy",
            ),
            (CloseError::Shutdown(cancelled()), 503, "stopping"),
            (
                CloseError::SpliceInProgress { channel_id },
                409,
                "splice-unlocked",
            ),
            (
                CloseError::SpliceStarting {
                    waited: Duration::from_secs(10),
                },
                503,
                "splice-starting",
            ),
            (
                CloseError::SpliceUnlocked {
                    channel_id,
                    splice: UnlockedSplice::Signed(signed),
                },
                409,
                "splice-unlocked",
            ),
            (
                CloseError::StoreFreshnessUnproven,
                409,
                "store-freshness-unproven",
            ),
        ] {
            let details = Problem::from(error).details();
            assert_eq!(
                (details.status, details.kind),
                (status, format!("/problems/{slug}"))
            );
        }
    }

    #[test]
    fn every_routing_fee_error_maps_to_its_status_and_type() {
        let amount = Msat(1_000);
        let max_fee = MaxRoutingFee(Msat(50_010));
        let PayError::FailStopped { stop, .. } = fail_stopped() else {
            unreachable!("fail_stopped builds that variant")
        };
        for (error, status, slug) in [
            (
                RoutingFeeError::AmountGiven {
                    payment_hash: HASH,
                    invoice: amount,
                    given: amount,
                },
                422,
                "amount-given",
            ),
            (
                RoutingFeeError::AmountMissing { payment_hash: HASH },
                422,
                "amount-missing",
            ),
            (
                RoutingFeeError::AmountZero { payment_hash: HASH },
                422,
                "zero-amount",
            ),
            (
                RoutingFeeError::FailStopped {
                    payment_hash: HASH,
                    stop,
                },
                503,
                "fail-stopped",
            ),
            (
                RoutingFeeError::NotRunning {
                    payment_hash: HASH,
                    source: NodeError::NotRunning,
                },
                503,
                "stopping",
            ),
            (
                RoutingFeeError::OtherNetwork {
                    payment_hash: HASH,
                    currency: InvoiceCurrency::Bitcoin,
                    network: Network::Regtest,
                },
                422,
                "other-network",
            ),
            (
                RoutingFeeError::Shutdown {
                    payment_hash: HASH,
                    source: cancelled(),
                },
                503,
                "stopping",
            ),
            (
                RoutingFeeError::Unexpected {
                    amount,
                    max_fee,
                    payment_hash: HASH,
                    source: NodeError::PaymentSendingFailed,
                },
                500,
                "fee-estimate-failed",
            ),
        ] {
            let details = Problem::from(error).details();
            assert_eq!(
                (details.status, details.kind),
                (status, format!("/problems/{slug}"))
            );
        }
    }

    #[test]
    fn a_store_failure_at_a_send_is_record_failed() {
        let details = Problem::from(PayError::RecordFailed {
            payment_hash: HASH,
            max_fee: tender_node::MaxRoutingFee(Msat(1)),
            source: NodeError::PersistenceFailed,
        })
        .details();
        assert_eq!(
            (details.status, details.kind.as_str()),
            (500, "/problems/record-failed")
        );
    }

    #[test]
    fn a_corrupt_payment_record_is_payments_unreadable_not_send_refused() {
        let details = Problem::from(PayError::Payment {
            payment_hash: HASH,
            source: NodeError::CorruptPaymentRecord,
        })
        .details();
        assert_eq!(
            (details.status, details.kind.as_str(), details.causes),
            (
                500,
                "/problems/payments-unreadable",
                vec![
                    format!("reading payment {HASH}"),
                    "The persisted payment record is corrupt.".to_string(),
                ]
            )
        );
    }

    #[test]
    fn every_invoice_entry_error_maps_to_its_problem_type() {
        let kv_corrupt = tender_node::KvError::CorruptRecord {
            secondary: "invoices".to_string(),
            key: HASH.to_string(),
            source: tender_node::RecordDecodeError::Empty,
        };
        let kv_invalid = tender_node::KvError::CorruptRecord {
            secondary: "invoices".to_string(),
            key: HASH.to_string(),
            source: tender_node::RecordDecodeError::UnreadableValue("bad decrypt".to_string()),
        };
        for (error, status, kind) in [
            (
                InvoiceEntryError::ClaimInProgress { payment_hash: HASH },
                503,
                "/problems/claim-in-progress",
            ),
            (
                InvoiceEntryError::CorruptPaymentRecord {
                    payment_hash: HASH,
                    source: NodeError::CorruptPaymentRecord,
                },
                500,
                "/problems/payments-unreadable",
            ),
            (
                InvoiceEntryError::CorruptRecord(kv_corrupt),
                500,
                "/problems/invoice-unreadable",
            ),
            (
                InvoiceEntryError::InvalidKey {
                    key: "not-a-hash".to_string(),
                },
                500,
                "/problems/invoice-unreadable",
            ),
            (
                InvoiceEntryError::MissingRecord { payment_hash: HASH },
                500,
                "/problems/invoice-unreadable",
            ),
            (
                InvoiceEntryError::UnreadableValue(kv_invalid),
                500,
                "/problems/invoice-unreadable",
            ),
            (
                InvoiceEntryError::Unrecorded { payment_hash: HASH },
                500,
                "/problems/payments-unreadable",
            ),
        ] {
            let details = Problem::from(error).details();
            assert_eq!(
                (details.status, details.kind.as_str()),
                (status, kind),
                "{details:?}"
            );
        }
    }

    #[test]
    fn invoices_page_errors_include_next_only_after_listing_succeeds() {
        let cursor = InvoiceCursor::new(b"42".to_vec()).unwrap();
        let cursor_text = cursor.to_string();
        let list_io = || tender_node::KvError::Io {
            operation: Box::new(tender_node::KvOperation::List {
                primary: "tender".to_string(),
                secondary: "invoices".to_string(),
            }),
            source: std::io::Error::other("disk"),
        };
        let invalid = Problem::from(InvoicesError::InvalidCursor {
            cursor: cursor.clone(),
            source: tender_node::InvalidCursorCause::Rejected(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "bad token",
            )),
        })
        .details();
        assert_eq!(invalid.status, 400);
        assert_eq!(invalid.kind, "/problems/invalid-cursor");
        assert!(!invalid.fields.contains_key("next"), "{invalid:?}");

        let list = Problem::from(InvoicesError::List { source: list_io() }).details();
        assert_eq!(list.status, 500);
        assert_eq!(list.kind, "/problems/invoice-unreadable");
        assert!(!list.fields.contains_key("next"), "{list:?}");

        let clock_err = std::time::UNIX_EPOCH
            .duration_since(std::time::UNIX_EPOCH + Duration::from_secs(1))
            .unwrap_err();
        for next in [Some(cursor.clone()), None] {
            let expected = next.as_ref().map_or(Value::Null, |_| json!(cursor_text));
            for (error, status, kind) in [
                (
                    InvoicesError::Clock {
                        next: next.clone(),
                        source: clock_err.clone(),
                    },
                    500,
                    "/problems/clock-before-epoch",
                ),
                (
                    InvoicesError::Kv {
                        next: next.clone(),
                        source: list_io(),
                    },
                    500,
                    "/problems/invoice-unreadable",
                ),
                (
                    InvoicesError::LookupMismatch {
                        next: next.clone(),
                        asked: 2,
                        answered: 1,
                    },
                    500,
                    "/problems/payments-unreadable",
                ),
                (
                    InvoicesError::NotRunning {
                        next: next.clone(),
                        source: NodeError::NotRunning,
                    },
                    503,
                    "/problems/stopping",
                ),
                (
                    InvoicesError::Payments {
                        next: next.clone(),
                        source: NodeError::PersistenceFailed,
                    },
                    500,
                    "/problems/payments-unreadable",
                ),
                (
                    InvoicesError::Shutdown {
                        next: next.clone(),
                        source: cancelled(),
                    },
                    503,
                    "/problems/stopping",
                ),
            ] {
                let details = Problem::from(error).details();
                assert_eq!(
                    (
                        details.status,
                        details.kind.as_str(),
                        details.fields.get("next")
                    ),
                    (status, kind, Some(&expected)),
                    "{details:?}"
                );
            }
        }
    }

    #[test]
    fn a_text_naming_an_invoice_already_sent_to_is_a_conflict_pointing_at_that_send() {
        let text = two_invoices(Duration::from_hours(500_000));
        let unexpired = || PayError::SentToAnother {
            input: text.clone(),
            pays: HASH,
            sent: SENT,
            state: tender_node::SendState::Succeeded { fee: None },
        };
        let after_expiry = || ParseInvoiceError::SentToAnother {
            pays: HASH,
            sent: SENT,
            state: tender_node::SendState::Pending,
            expired: Box::new(expired()),
        };
        let path = format!("/payments/{}", "09".repeat(32));
        let members = Map::from_iter([
            ("payment_hash".to_string(), json!("07".repeat(32))),
            ("sent_payment_hash".to_string(), json!("09".repeat(32))),
        ]);
        let both =
            |cause: &String| cause.contains(&"07".repeat(32)) && cause.contains(&"09".repeat(32));
        for (problem, causes) in [
            (Problem::from(unexpired()), chain(&unexpired())),
            (Problem::from(after_expiry()), chain(&after_expiry())),
        ] {
            assert!(
                causes.iter().any(|cause| cause.contains(&text)),
                "{causes:?}"
            );
            assert!(causes.iter().any(both), "{causes:?}");
            let details = problem.details();
            assert_eq!(
                (
                    details.status,
                    details.kind.as_str(),
                    details.causes,
                    details.fields
                ),
                (409, "/problems/other-invoice-sent", causes, members.clone())
            );
        }
        for problem in [Problem::from(unexpired()), Problem::from(after_expiry())] {
            assert_eq!(location(problem), Some(path.clone()));
        }
    }

    #[test]
    fn a_send_over_what_one_payment_can_carry_is_refused_naming_the_most_it_can() {
        let error = PayError::AmountOverLimit {
            payment_hash: HASH,
            amount: Msat(120_000_000),
            limit: Msat(49_500_000),
        };
        let problem = WalletProblem::AmountOverLimit {
            limit: Msat(49_500_000),
        };
        assert_eq!(
            Problem::from(error).details(),
            ProblemDetails {
                kind: "/problems/amount-over-limit".to_string(),
                title: problem.title().to_string(),
                status: 422,
                detail: problem.detail().to_string(),
                causes: vec![format!(
                    "sending 120000000 msat for payment {HASH}: that is over the 49500000 msat \
                     one payment can carry now, routing fees included"
                )],
                fields: serde_json::Map::from_iter([("limit_msat".to_string(), "49500000".into())]),
            }
        );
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
    fn a_send_the_node_refuses_over_the_limit_with_its_fees_names_both_limits() {
        let error = PayError::SendOverLimit {
            payment_hash: HASH,
            amount: Msat(49_500_000),
            max_fee: MaxRoutingFee(Msat(545_000)),
            limit: Msat(49_500_000),
            source: NodeError::RouteNotFound,
        };
        let problem = WalletProblem::SendRefusedOverLimit {
            limit: Msat(49_500_000),
            max_fee: MaxRoutingFee(Msat(545_000)),
        };
        assert_eq!(
            Problem::from(error).details(),
            ProblemDetails {
                kind: "/problems/send-refused".to_string(),
                title: WalletProblem::SendRefused.title().to_string(),
                status: 422,
                detail: problem.detail().to_string(),
                causes: vec![
                    format!(
                        "sending 49500000 msat for payment {HASH} within 545000 msat of routing \
                         fees: no route, and the amount with its routing-fee limit is over the \
                         49500000 msat one payment can carry now"
                    ),
                    NodeError::RouteNotFound.to_string(),
                ],
                fields: serde_json::Map::from_iter([
                    ("limit_msat".to_string(), "49500000".into()),
                    ("max_routing_fee_msat".to_string(), "545000".into()),
                ]),
            }
        );
    }

    #[test]
    fn a_send_to_an_invoice_of_another_network_is_refused_naming_its_currency_and_the_wallets() {
        let error = PayError::OtherNetwork {
            payment_hash: tender_node::PaymentHash([7; 32]),
            currency: InvoiceCurrency::Signet,
            network: Network::Regtest,
        };
        let problem = WalletProblem::OtherNetwork {
            found: Found::Bolt11(InvoiceCurrency::Signet),
            network: Network::Regtest,
        };
        assert_eq!(
            Problem::from(error).details(),
            ProblemDetails {
                kind: "/problems/other-network".to_string(),
                title: problem.title().to_string(),
                status: 422,
                detail: problem.detail().to_string(),
                causes: vec![format!(
                    "the invoice for payment {} is of BOLT 11 currency tbs, not of regtest, the \
                     wallet's network",
                    "07".repeat(32)
                )],
                fields: serde_json::Map::from_iter([
                    ("invoice_currency".to_string(), "tbs".into()),
                    ("wallet_network".to_string(), "regtest".into()),
                ]),
            }
        );
    }

    #[test]
    fn a_send_to_a_simnet_invoice_names_its_currency_as_its_prefix_does() {
        let details = Problem::from(PayError::OtherNetwork {
            payment_hash: tender_node::PaymentHash([7; 32]),
            currency: InvoiceCurrency::Simnet,
            network: Network::Regtest,
        })
        .details();
        assert_eq!(
            (details.status, details.kind, details.fields),
            (
                422,
                "/problems/other-network".to_string(),
                serde_json::Map::from_iter([
                    ("invoice_currency".to_string(), "sb".into()),
                    ("wallet_network".to_string(), "regtest".into()),
                ])
            )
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
        assert_eq!(details.fields.get("reason"), Some(&json!("unavailable")));
        assert!(details.detail.contains("Ask again once the server answers"));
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
    fn a_send_with_bound_rejected_snapshot_does_not_advise_waiting_for_the_server() {
        let bound_err = tender_node::GraphSyncBoundError::SnapshotTooLarge {
            actual: None,
            max: 15_728_640,
        };
        let error = PayError::NoSnapshot {
            payment_hash: tender_node::PaymentHash([8; 32]),
            max_fee: tender_core::fee_limit::MaxRoutingFee(Msat(1)),
            rgs_url: "http://127.0.0.1:1".parse().unwrap(),
            source: NodeError::GossipUpdateBoundExceeded(bound_err),
        };
        let details = Problem::from(error).details();
        assert_eq!(details.status, 503);
        assert_eq!(details.kind, "/problems/no-snapshot");
        assert_eq!(details.fields.get("reason"), Some(&json!("bound_exceeded")));
        assert!(!details.detail.contains("Ask again once the server answers"));
        assert!(!details.detail.contains("configured RGS limits"));
        assert!(details.detail.contains("larger than the wallet accepts"));
        assert!(
            details
                .detail
                .contains("Check that the RGS URL names a Rapid Gossip Sync server")
        );
        assert_eq!(
            details.causes,
            vec![
                format!(
                    "sending payment {} within 1 msat of routing fees: no route on the invoice's \
                     route hints alone, and no snapshot of the network from http://127.0.0.1:1",
                    "08".repeat(32)
                ),
                NodeError::GossipUpdateBoundExceeded(bound_err).to_string(),
            ]
        );
    }

    #[test]
    fn an_invoice_made_but_not_recorded_says_so() {
        let details = Problem::from(ReceiveError::Record {
            payment_hash: tender_node::PaymentHash([1; 32]),
            source: tender_node::KvError::Io {
                operation: Box::new(tender_node::KvOperation::Write {
                    primary: "tender".to_string(),
                    secondary: "invoices".to_string(),
                    key: "01".repeat(32),
                }),
                source: std::io::Error::other("disk full"),
            },
        })
        .details();
        assert_eq!(details.status, 500);
        assert_eq!(details.kind, "/problems/invoice-unrecorded");
    }

    #[test]
    fn an_unparseable_invoice_is_bad_request_and_shutdown_is_stopping() {
        let text = "lightning:lnbcrt1nonsense";
        let invalid = tender_core::scan::scan(text, Network::Regtest, Duration::ZERO).unwrap_err();
        let expected_causes = chain(&invalid);
        assert_eq!(
            expected_causes.get(..2),
            Some(
                [
                    format!("{text:?} does not parse as payment instructions"),
                    "not a valid BOLT 11 invoice".to_string(),
                ]
                .as_slice()
            ),
            "{expected_causes:?}"
        );
        let bad = Problem::from(ParseInvoiceError::Scan(invalid)).details();
        assert_eq!(bad.status, 400);
        assert_eq!(bad.kind, "/problems/invoice-unparseable");
        assert_eq!(bad.causes, expected_causes);

        let stopping = Problem::from(ParseInvoiceError::Shutdown(cancelled())).details();
        assert_eq!(stopping.status, 503);
        assert_eq!(stopping.kind, "/problems/stopping");
    }

    #[test]
    fn a_clock_before_the_epoch_fails_a_parse_as_the_wallets_own() {
        let before_epoch = std::time::UNIX_EPOCH
            .duration_since(std::time::UNIX_EPOCH + Duration::from_secs(1))
            .unwrap_err();
        let details = Problem::from(ParseInvoiceError::Clock(before_epoch)).details();
        assert_eq!(details.status, 500);
        assert_eq!(details.kind, "/problems/clock-before-epoch");
    }

    const SCANNED: &str = "bitcoin:?lightning=x";

    /// Pins the problem a refused scan answers: its status, type, members and every cause.
    fn assert_scan_problem(error: ScanError, status: u16, slug: &str, fields: Vec<(&str, Value)>) {
        let causes = chain(&error);
        let details = Problem::from(ParseInvoiceError::Scan(error)).details();
        assert_eq!(
            (details.status, details.kind, details.causes, details.fields),
            (
                status,
                format!("/problems/{slug}"),
                causes,
                fields
                    .into_iter()
                    .map(|(name, value)| (name.to_string(), value))
                    .collect()
            ),
        );
    }

    #[test]
    fn each_scan_refusal_without_members_has_its_status_and_type() {
        use tender_node::{Malformed, ParserContract};

        let input = || SCANNED.to_string();
        let refusals = [
            (
                ScanError::Bolt12 { input: input() },
                422,
                "bolt12-unsupported",
            ),
            (expired(), 422, "invoice-expired"),
            (
                ScanError::ExpiredByParser { input: input() },
                422,
                "invoice-expired",
            ),
            (
                ScanError::Inconsistent {
                    input: input(),
                    why: "the amounts differ",
                },
                400,
                "instructions-inconsistent",
            ),
            (
                ScanError::Malformed {
                    input: input(),
                    cause: Malformed::Unrecognized,
                },
                400,
                "invoice-unparseable",
            ),
            (
                ScanError::OnChainOnly { input: input() },
                422,
                "onchain-only",
            ),
            (
                ScanError::Parser {
                    input: input(),
                    broke: ParserContract::Pending,
                },
                500,
                "parser-contract",
            ),
            (
                ScanError::RequiredParameter { input: input() },
                422,
                "required-parameter",
            ),
        ];
        for (error, status, slug) in refusals {
            assert_scan_problem(error, status, slug, Vec::new());
        }
    }

    #[test]
    fn an_unsupported_method_is_named_in_method() {
        for (method, code) in [
            (Method::Bark, "bark"),
            (Method::Bip353, "bip353"),
            (Method::Cashu, "cashu"),
            (Method::HumanReadableName, "human-readable-name"),
            (Method::Lnurl, "lnurl"),
        ] {
            let error = ScanError::UnsupportedMethod {
                input: SCANNED.to_string(),
                method,
            };
            assert_scan_problem(
                error,
                422,
                "method-unsupported",
                vec![("method", code.into())],
            );
        }
    }

    #[test]
    fn text_of_another_network_names_what_it_found_and_the_wallets_network() {
        use tender_node::Found;

        const SIGNET_ADDRESS: &str =
            "tb1p0vztr8q25czuka5u4ta5pqu0h8dxkf72mam89cpg4tg40fm8wgmqp3gv99";
        /// Signet's genesis block hash, `00000008…1ef6`, in the byte order BOLT 12's `chains` has.
        const SIGNET_CHAIN: &str =
            "f61eee3b63a380a477a063af32b2bbc97c9ff9f01f2c4225e973988108000000";
        for (found, member) in [
            (
                Found::Bark { testnet: false },
                ("bark_network", "mainnet".into()),
            ),
            (
                Found::Bark { testnet: true },
                ("bark_network", "test".into()),
            ),
            (
                Found::Bolt11(InvoiceCurrency::Signet),
                ("invoice_currency", "tbs".into()),
            ),
            (
                Found::Bolt12(vec![ChainHash::SIGNET]),
                ("offer_chains", json!([SIGNET_CHAIN])),
            ),
            (
                Found::OnChain(SIGNET_ADDRESS.parse().unwrap()),
                ("address", SIGNET_ADDRESS.into()),
            ),
        ] {
            let error = ScanError::WrongNetwork {
                input: SCANNED.to_string(),
                network: Network::Regtest,
                found,
            };
            assert_scan_problem(
                error,
                422,
                "other-network",
                vec![member, ("wallet_network", "regtest".into())],
            );
        }
    }

    #[test]
    fn a_send_record_with_an_unsupported_version_is_500_naming_record_and_version() {
        let key = "01".repeat(32);
        let details = Problem::from(PayError::Kv(tender_node::KvError::CorruptRecord {
            secondary: "sends".to_string(),
            key: key.clone(),
            source: tender_node::RecordDecodeError::UnsupportedVersion { found: 2, known: 1 },
        }))
        .details();
        assert_eq!(details.status, 500);
        assert_eq!(details.kind, "/problems/record-failed");
        assert!(
            details
                .causes
                .iter()
                .any(|cause| cause.contains(&format!("tender/sends/{key}"))),
            "{:?}",
            details.causes
        );
        assert!(
            details
                .causes
                .iter()
                .any(|cause| cause.contains("version 2")),
            "{:?}",
            details.causes
        );
    }

    #[test]
    fn an_in_flight_inbound_claim_answers_503() {
        let details = Problem::from(InvoiceError::ClaimInProgress {
            payment_hash: tender_node::PaymentHash([7; 32]),
        })
        .details();
        assert_eq!(details.status, 503);
        assert_eq!(details.kind, "/problems/claim-in-progress");
    }

    #[test]
    fn an_invoice_record_with_an_unsupported_version_is_500_naming_record_and_version() {
        let key = "07".repeat(32);
        let details = Problem::from(InvoiceError::Kv(tender_node::KvError::CorruptRecord {
            secondary: "invoices".to_string(),
            key: key.clone(),
            source: tender_node::RecordDecodeError::UnsupportedVersion { found: 2, known: 1 },
        }))
        .details();
        assert_eq!(details.status, 500);
        assert_eq!(details.kind, "/problems/invoice-unreadable");
        assert!(
            details
                .causes
                .iter()
                .any(|cause| cause.contains(&format!("tender/invoices/{key}"))),
            "{:?}",
            details.causes
        );
        assert!(
            details
                .causes
                .iter()
                .any(|cause| cause.contains("version 2")),
            "{:?}",
            details.causes
        );
    }

    fn onchain_problem(reason: &OnchainSendReason, kind: ErrorKind) -> Problem {
        Problem::wallet(onchain_send_problem(reason), kind, reason)
    }

    #[test]
    fn onchain_send_conflicts_carry_location_and_expected_fields() {
        use tender_core::fee_rate::ResolvedRate;
        use tender_core::onchain_send::Amount;
        use tender_node::bitcoin::Address;
        use tender_node::bitcoin::address::NetworkUnchecked;
        use tender_node::{OnchainPayment, OnchainSendState};

        let id = OnchainSendId([0xaa; 32]);
        let existing_id = OnchainSendId([0xbb; 32]);
        let payment = |id| OnchainPayment {
            id,
            address: "bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080"
                .parse::<Address<NetworkUnchecked>>()
                .unwrap()
                .assume_checked(),
            amount: Amount::Exact(Msat(50_000_000).try_into().unwrap()),
            built_amount: Some(Sat(50_000)),
            estimate: FeeRate::from_sat_per_kwu(500),
            rate: ResolvedRate::Estimate(FeeRate::from_sat_per_kwu(500)),
            state: OnchainSendState::Negotiating,
            bump_id: None,
        };
        let check = |reason: OnchainSendReason, expected_kind: &str, expected_loc: &str| {
            let details = onchain_problem(&reason, ErrorKind::State).details();
            assert_eq!(details.status, 409);
            assert_eq!(details.kind, expected_kind);
            let response = onchain_problem(&reason, ErrorKind::State).into_response();
            assert_eq!(response.status(), StatusCode::CONFLICT);
            assert_eq!(response.headers()[LOCATION], expected_loc);
        };
        check(
            OnchainSendReason::Underway {
                existing: Box::new(payment(id)),
            },
            tender_api::PROBLEM_ONCHAIN_PAYMENT_EXISTS,
            &format!("/onchain-payments/{id}"),
        );
        check(
            OnchainSendReason::OtherRequest {
                existing: Box::new(payment(id)),
            },
            tender_api::PROBLEM_ONCHAIN_PAYMENT_ID_CONFLICT,
            &format!("/onchain-payments/{id}"),
        );
        let duplicate = OnchainSendReason::DuplicateInFlight {
            existing: Box::new(payment(existing_id)),
        };
        let details = onchain_problem(&duplicate, ErrorKind::State).details();
        assert_eq!(details.status, 409);
        assert_eq!(details.kind, tender_api::PROBLEM_ONCHAIN_PAYMENT_DUPLICATE);
        assert_eq!(details.fields["existing_id"], existing_id.to_string());
        let response = onchain_problem(&duplicate, ErrorKind::State).into_response();
        assert_eq!(
            response.headers()[LOCATION],
            format!("/onchain-payments/{existing_id}")
        );
    }

    #[test]
    fn onchain_send_rule_refusals_carry_limits_and_estimates() {
        use tender_core::fee_rate::ResolvedRate;
        use tender_core::onchain_send::LeftOut;

        let dust = onchain_problem(
            &OnchainSendReason::Refused(OnchainRefused::BelowDust {
                amount: Sat(100),
                limit: Sat(294),
            }),
            ErrorKind::Rule,
        )
        .details();
        assert_eq!(dust.status, 422);
        assert_eq!(dust.kind, "/problems/amount-below-dust");
        assert_eq!(dust.fields["amount_msat"], "100000");
        assert_eq!(dust.fields["limit_msat"], "294000");

        let max = onchain_problem(
            &OnchainSendReason::Refused(OnchainRefused::OverMaximum {
                amount: Sat(100_000),
                left_out: LeftOut {
                    locked: Sat(0),
                    unconfirmed: Sat(0),
                },
                max: Sat(80_000),
                rate: ResolvedRate::Estimate(FeeRate::from_sat_per_kwu(500)),
            }),
            ErrorKind::Rule,
        )
        .details();
        assert_eq!(max.status, 422);
        assert_eq!(max.kind, "/problems/amount-over-maximum");
        assert_eq!(max.fields["max_msat"], "80000000");

        let below = onchain_problem(
            &OnchainSendReason::Rate(RateRefused::BelowEstimate {
                named: SatPerKvb::new(1_000).unwrap(),
                estimate: FeeRate::from_sat_per_kwu(1_000),
            }),
            ErrorKind::Rule,
        )
        .details();
        assert_eq!(below.status, 422);
        assert_eq!(below.kind, "/problems/fee-rate-below-estimate");
        assert_eq!(below.fields["fee_rate_sat_per_kvb"], 1_000);
        assert_eq!(below.fields["estimate_sat_per_kvb"], 4_000);

        let over = onchain_problem(
            &OnchainSendReason::Rate(RateRefused::OverLimit {
                estimate: FeeRate::from_sat_per_kwu(7_500),
                limit: MaxOnchainSendFeeRate::default(),
            }),
            ErrorKind::Rule,
        )
        .details();
        assert_eq!(over.status, 422);
        assert_eq!(over.kind, "/problems/fee-rate-over-limit");
        assert_eq!(over.fields["estimate_sat_per_kvb"], 30_000);
        assert_eq!(over.fields["limit_sat_per_kvb"], 15_000);

        let nothing = onchain_problem(
            &OnchainSendReason::Refused(OnchainRefused::NothingToSend {
                left_out: LeftOut {
                    locked: Sat(0),
                    unconfirmed: Sat(0),
                },
                rate: ResolvedRate::Estimate(FeeRate::from_sat_per_kwu(500)),
            }),
            ErrorKind::Rule,
        )
        .details();
        assert_eq!(nothing.status, 422);
        assert_eq!(nothing.kind, "/problems/nothing-to-send");
    }

    #[test]
    fn onchain_send_splice_unlocked_and_wrong_network_refusals() {
        use tender_core::balance::SignedSplice;
        use tender_core::receive::UnlockedSplice;
        use tender_node::bitcoin::address::NetworkUnchecked;
        use tender_node::bitcoin::hashes::Hash as _;
        use tender_node::bitcoin::{Address, Txid};

        let negotiating = onchain_problem(
            &OnchainSendReason::Refused(OnchainRefused::SpliceUnlocked(
                UnlockedSplice::Negotiating,
            )),
            ErrorKind::State,
        )
        .details();
        assert_eq!(negotiating.status, 409);
        assert_eq!(negotiating.kind, "/problems/splice-unlocked");
        assert!(negotiating.fields.is_empty(), "{negotiating:?}");
        assert!(negotiating.detail.contains("being negotiated"));

        let txid = Txid::from_byte_array([0xcd; 32]);
        let signed = onchain_problem(
            &OnchainSendReason::Refused(OnchainRefused::SpliceUnlocked(UnlockedSplice::Signed(
                SignedSplice {
                    txid,
                    confirmations: 2,
                },
            ))),
            ErrorKind::State,
        )
        .details();
        assert_eq!(signed.status, 409);
        assert_eq!(signed.kind, "/problems/splice-unlocked");
        assert_eq!(signed.fields["txid"], txid.to_string());
        assert_eq!(signed.fields["confirmations"], 2);

        let mainnet_str = "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4";
        let mainnet: Address<NetworkUnchecked> = mainnet_str.parse().unwrap();
        let source = mainnet
            .clone()
            .require_network(tender_node::bitcoin::Network::Regtest)
            .unwrap_err();
        let wrong_net = onchain_problem(
            &OnchainSendReason::OtherNetwork {
                address: Box::new(mainnet),
                network: Network::Regtest,
                source,
            },
            ErrorKind::Rule,
        )
        .details();
        assert_eq!(wrong_net.status, 422);
        assert_eq!(wrong_net.kind, "/problems/other-network");
        assert_eq!(wrong_net.fields["wallet_network"], "regtest");
        assert_eq!(wrong_net.fields["address"], mainnet_str);
    }

    #[test]
    fn direct_onchain_send_errors_map_to_expected_problems() {
        use tender_core::fee_rate::ResolvedRate;

        let direct_refused = onchain_problem(
            &OnchainSendReason::DirectRefused {
                amount: tender_core::onchain_send::Amount::All,
                rate: FeeRate::from_sat_per_kwu(500),
                source: NodeError::InsufficientFunds,
            },
            ErrorKind::Transient,
        )
        .details();
        assert_eq!(direct_refused.status, 503);
        assert_eq!(direct_refused.kind, "/problems/direct-send-refused");

        let cannot_direct = onchain_problem(
            &OnchainSendReason::CannotSendDirect {
                rate: ResolvedRate::Estimate(FeeRate::from_sat_per_kwu(500)),
                source: NodeError::NotRunning,
            },
            ErrorKind::Transient,
        )
        .details();
        assert_eq!(cannot_direct.status, 503);
        assert_eq!(cannot_direct.kind, "/problems/direct-send-refused");

        let corrupt_prepared = onchain_problem(
            &OnchainSendReason::Unread(SettleError::CorruptPrepared {
                id: OnchainSendId([1; 32]),
                version: 0,
            }),
            ErrorKind::Internal,
        )
        .details();
        assert_eq!(corrupt_prepared.status, 500);
        assert_eq!(corrupt_prepared.kind, "/problems/record-failed");

        let signed_unrecorded = onchain_problem(
            &OnchainSendReason::SignedUnrecorded(tender_node::KvError::Io {
                operation: Box::new(tender_node::KvOperation::Write {
                    primary: "tender".to_string(),
                    secondary: "onchain_payments".to_string(),
                    key: "01".repeat(32),
                }),
                source: std::io::Error::other("disk full"),
            }),
            ErrorKind::Internal,
        )
        .details();
        assert_eq!(signed_unrecorded.status, 500);
        assert_eq!(signed_unrecorded.kind, "/problems/record-failed");

        let close_unresolved = onchain_problem(
            &OnchainSendReason::Refused(OnchainRefused::CloseUnresolved),
            ErrorKind::Transient,
        )
        .details();
        assert_eq!(close_unresolved.status, 503);
        assert_eq!(close_unresolved.kind, "/problems/channel-unusable");
        assert!(close_unresolved.detail.contains("closed channel"));

        let exhausted = onchain_problem(
            &OnchainSendReason::DirectVersionExhausted,
            ErrorKind::Internal,
        )
        .details();
        assert_eq!(exhausted.status, 500);
        assert_eq!(exhausted.kind, "/problems/onchain-send-failed");
    }

    fn sample_onchain_payment(
        id: OnchainSendId,
        state: OnchainSendState,
    ) -> tender_node::OnchainPayment {
        use tender_core::onchain_send::{Amount, ExactAmount};
        use tender_node::bitcoin::Address;
        use tender_node::bitcoin::address::NetworkUnchecked;

        tender_node::OnchainPayment {
            id,
            address: "bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080"
                .parse::<Address<NetworkUnchecked>>()
                .unwrap()
                .assume_checked(),
            amount: Amount::Exact(ExactAmount::try_from(Msat(50_000_000)).unwrap()),
            built_amount: Some(Sat(50_000)),
            estimate: FeeRate::from_sat_per_kwu(500),
            rate: tender_core::fee_rate::ResolvedRate::Estimate(FeeRate::from_sat_per_kwu(500)),
            state,
            bump_id: None,
        }
    }

    #[test]
    fn bump_onchain_rule_and_state_errors_map_fields_and_locations() {
        use std::num::NonZeroU32;

        use tender_core::onchain_send::{SignedSend, Version};
        use tender_node::OnchainSendFailure;
        use tender_node::bitcoin::Txid;
        use tender_node::bitcoin::hashes::Hash as _;

        let id = OnchainSendId([0xab; 32]);
        let path = format!("/onchain-payments/{id}");
        let bump = |reason, kind| problem_for_bump(&reason, kind, &reason);

        let not_found = bump(BumpOnchainReason::NotFound, ErrorKind::State).details();
        assert_eq!(not_found.status, 404);
        assert_eq!(not_found.kind, "/problems/not-found");

        let too_low = bump(
            BumpOnchainReason::FeeRateBelowMinimum {
                min: FeeRate::from_sat_per_kwu(2_501),
                rate: SatPerKvb::new(5_000).unwrap(),
            },
            ErrorKind::Rule,
        )
        .details();
        assert_eq!(too_low.status, 422);
        assert_eq!(too_low.kind, "/problems/bump-fee-rate-too-low");
        assert_eq!(too_low.fields["fee_rate_sat_per_kvb"], 5_000);
        assert_eq!(too_low.fields["min_fee_rate_sat_per_kvb"], 10_004);

        let funds = bump(
            BumpOnchainReason::InsufficientFunds {
                rate: SatPerKvb::new(10_000).unwrap(),
            },
            ErrorKind::Rule,
        )
        .details();
        assert_eq!(funds.status, 422);
        assert_eq!(funds.kind, "/problems/bump-insufficient-funds");
        assert_eq!(funds.fields["fee_rate_sat_per_kvb"], 10_000);

        for (in_progress, expected_kind) in [
            (true, "/problems/onchain-payment-bump-in-progress"),
            (false, "/problems/onchain-payment-not-bumpable"),
        ] {
            let make = || {
                let existing = Box::new(sample_onchain_payment(id, OnchainSendState::Negotiating));
                let reason = if in_progress {
                    BumpOnchainReason::BumpInProgress { existing }
                } else {
                    BumpOnchainReason::NotBumpable { existing }
                };
                bump(reason, ErrorKind::State)
            };
            let response = make().into_response();
            assert_eq!(response.status(), StatusCode::CONFLICT);
            assert_eq!(response.headers()[LOCATION], path);
            assert_eq!(make().details().kind, expected_kind);
        }

        let txid = Txid::from_byte_array([7; 32]);
        for (state, expected) in [
            (OnchainSendState::Negotiating, "negotiating"),
            (
                OnchainSendState::Signed(SignedSend {
                    state: SignedState::Confirmed {
                        confirmations: NonZeroU32::new(1).unwrap(),
                    },
                    version: Version { txid, cost: None },
                }),
                "confirmed",
            ),
            (
                OnchainSendState::Signed(SignedSend {
                    state: SignedState::Conflicted,
                    version: Version { txid, cost: None },
                }),
                "conflicted",
            ),
            (
                OnchainSendState::Failed(OnchainSendFailure::Refused),
                "failed",
            ),
        ] {
            let make = || {
                bump(
                    BumpOnchainReason::NotConfirming {
                        existing: Box::new(sample_onchain_payment(id, state)),
                    },
                    ErrorKind::State,
                )
            };
            let details = make().details();
            assert_eq!(details.status, 409);
            assert_eq!(details.kind, "/problems/onchain-payment-not-confirming");
            assert_eq!(details.fields["state"], expected);
            assert_eq!(make().into_response().headers()[LOCATION], path);
        }
    }

    #[test]
    fn bump_onchain_transient_errors_map_to_problems() {
        let bump = |reason| {
            Problem::wallet(bump_onchain_problem(&reason), ErrorKind::Transient, &reason).details()
        };
        let rate = SatPerKvb::new(10_000).unwrap();
        let stop = tender_node::FailStop {
            operation: tender_ldk_engine::FailStopOperation::PreparedOnchainTxWrite,
            record: tender_ldk_engine::FailStopRecord::Wallet,
            cause: tender_ldk_engine::FailStopCause::Cancelled,
        };
        for (reason, expected_kind) in [
            (
                BumpOnchainReason::CannotBumpDirect {
                    fee_rate: rate,
                    source: NodeError::InvalidFeeRate,
                },
                "/problems/bump-refused",
            ),
            (
                BumpOnchainReason::CannotBumpSplice {
                    fee_rate: rate,
                    source: NodeError::ChannelSplicingFailed,
                },
                "/problems/bump-refused",
            ),
            (
                BumpOnchainReason::ChannelUnusable,
                "/problems/channel-unusable",
            ),
            (
                BumpOnchainReason::CloseUnresolved,
                "/problems/channel-unusable",
            ),
            (BumpOnchainReason::Offline, "/problems/lsp-unavailable"),
            (
                BumpOnchainReason::SlotTaken {
                    waited: Duration::from_secs(10),
                },
                "/problems/splice-starting",
            ),
            (
                BumpOnchainReason::StateUnknown {
                    waited: Duration::from_secs(10),
                },
                "/problems/onchain-payment-busy",
            ),
            (
                BumpOnchainReason::FailStopped(Box::new(stop)),
                "/problems/fail-stopped",
            ),
        ] {
            let details = bump(reason);
            assert_eq!(details.status, 503, "{expected_kind}");
            assert_eq!(details.kind, expected_kind);
        }
    }

    #[test]
    fn bump_onchain_internal_errors_map_to_problems() {
        let id = OnchainSendId([0xab; 32]);
        let bump = |reason| {
            Problem::wallet(bump_onchain_problem(&reason), ErrorKind::Internal, &reason).details()
        };
        let kv_io = || tender_node::KvError::Io {
            operation: Box::new(tender_node::KvOperation::Write {
                primary: "tender".to_string(),
                secondary: "onchain_payments".to_string(),
                key: id.to_string(),
            }),
            source: std::io::Error::other("disk full"),
        };
        for (reason, expected_kind) in [
            (
                BumpOnchainReason::DirectVersionExhausted,
                "/problems/onchain-send-failed",
            ),
            (
                BumpOnchainReason::SignedUnrecorded(kv_io()),
                "/problems/record-failed",
            ),
            (
                BumpOnchainReason::Unrecorded(kv_io()),
                "/problems/record-failed",
            ),
            (
                BumpOnchainReason::Unread(SettleError::CorruptPrepared { id, version: 1 }),
                "/problems/record-failed",
            ),
            (
                BumpOnchainReason::Unsettled {
                    source: SettleError::Kv(kv_io()),
                    why: Box::new(BumpOnchainReason::InsufficientFunds {
                        rate: SatPerKvb::new(10_000).unwrap(),
                    }),
                },
                "/problems/record-failed",
            ),
        ] {
            let details = bump(reason);
            assert_eq!(details.status, 500, "{expected_kind}");
            assert_eq!(details.kind, expected_kind);
        }
    }

    #[test]
    fn an_activity_page_failure_keeps_next_once_the_keys_were_listed() {
        let cursor = tender_node::ActivityCursor::new(b"10".to_vec()).unwrap();
        let io = || tender_node::KvError::Io {
            operation: Box::new(tender_node::KvOperation::List {
                primary: "tender".to_string(),
                secondary: "activity".to_string(),
            }),
            source: std::io::Error::other("disk"),
        };
        let read = |error: ActivityPageError| {
            let details = Problem::from(error).details();
            (
                details.status,
                details.kind,
                details.fields.get("next").cloned(),
            )
        };
        let unreadable = "/problems/activity-unreadable".to_string();
        assert_eq!(
            read(ActivityPageError::InvalidCursor {
                cursor: cursor.clone(),
                source: tender_node::InvalidCursorCause::Rejected(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "bad token",
                )),
            }),
            (400, "/problems/invalid-cursor".to_string(), None)
        );
        assert_eq!(
            read(ActivityPageError::List { source: io() }),
            (500, unreadable.clone(), None)
        );
        for next in [Some(cursor), None] {
            let expected = Some(
                next.as_ref()
                    .map_or(Value::Null, |cursor| json!(cursor.to_string())),
            );
            assert_eq!(
                read(ActivityPageError::Kv {
                    next: next.clone(),
                    source: io(),
                }),
                (500, unreadable.clone(), expected.clone())
            );
            assert_eq!(
                read(ActivityPageError::CorruptMeta {
                    next: next.clone(),
                    source: Box::new(tender_node::CorruptMetaError::Decode(
                        tender_node::ActivityDecodeError::Empty
                    )),
                }),
                (500, unreadable.clone(), expected.clone())
            );
            assert_eq!(
                read(ActivityPageError::Task {
                    next: next.clone(),
                    source: cancelled(),
                }),
                (503, "/problems/stopping".to_string(), expected.clone())
            );
            assert_eq!(
                read(ActivityPageError::Task {
                    next: next.clone(),
                    source: panicked(),
                }),
                (500, unreadable.clone(), expected.clone())
            );
            assert_eq!(
                read(ActivityPageError::Shutdown {
                    next,
                    source: cancelled(),
                }),
                (503, "/problems/stopping".to_string(), expected)
            );
        }
    }

    #[test]
    fn a_service_that_gives_no_invoice_answers_by_what_it_did() {
        let host = || "pay.example".to_string();
        let answer = |error: LnurlError| {
            let details = Problem::from(error).details();
            (details.status, details.kind, details.detail)
        };
        for (error, status, kind) in [
            (
                LnurlError::RedirectRefused { host: host() },
                422,
                "/problems/lnurl-redirect-refused",
            ),
            (
                LnurlError::ServiceRefused {
                    host: host(),
                    reason: "closed".to_string(),
                },
                503,
                "/problems/lnurl-service-refused",
            ),
            (
                LnurlError::TimedOut {
                    waited: Duration::from_secs(15),
                },
                503,
                "/problems/lnurl-timed-out",
            ),
            (
                LnurlError::BodyTooLarge { host: host() },
                422,
                "/problems/lnurl-invalid-answer",
            ),
        ] {
            let (got_status, got_kind, _) = answer(error);
            assert_eq!((got_status, got_kind.as_str()), (status, kind));
        }
        for (hint, named) in [(NameHint::Bip353, true), (NameHint::None, false)] {
            let (status, _, detail) = answer(LnurlError::HttpStatus {
                host: host(),
                status: 404,
                hint,
            });
            assert_eq!(
                (status, detail.contains("BIP 353")),
                (503, named),
                "{detail}"
            );
        }
    }

    #[test]
    fn a_send_of_everything_that_cannot_be_sized_names_its_figures() {
        let below = LnurlSendError::SendAll(SendAllError::BelowMinimum {
            available: Msat(1_000),
            min: Msat(5_000),
            required_balance: Some(Msat(56_050)),
        });
        let details = Problem::from(below).details();
        assert_eq!(details.status, 422);
        assert_eq!(details.fields["required_balance_msat"], "56050");
        assert_eq!(details.fields["min_msat"], "5000");
        let unreachable = LnurlSendError::SendAll(SendAllError::BelowMinimum {
            available: Msat(0),
            min: Msat(u64::MAX),
            required_balance: None,
        });
        assert!(
            !Problem::from(unreachable)
                .details()
                .fields
                .contains_key("required_balance_msat")
        );
        let none = Problem::from(LnurlSendError::NoUsableChannel).details();
        assert_eq!(
            (none.status, none.kind.as_str()),
            (503, "/problems/no-usable-channel")
        );
        let fixed = Problem::from(Bolt11SendAllError::AmountGiven {
            payment_hash: HASH,
            invoice: Msat(1_000),
        })
        .details();
        assert_eq!(
            (fixed.status, fixed.kind.as_str()),
            (422, "/problems/all-to-fixed-amount")
        );
        let earlier = Problem::from(Bolt11SendAllError::Refused(PayError::Duplicate {
            payment_hash: HASH,
            state: SendState::Pending,
        }));
        assert_eq!(earlier.details().status, 409);
    }
}
