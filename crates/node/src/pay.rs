//! Spec 00, Fee limits: a send whose routing fee is held to its limit. Spec 01,
//! Invoices and sends: a send returns once the node has it, is read back by its invoice, and
//! the wallet records why its latest attempt failed, and a send can be checked and its fee
//! estimated before it is made.

use std::fmt;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, SystemTimeError, UNIX_EPOCH};

use tender_core::activity::{NotSendFailure, SendFailure};
use tender_core::amount::Msat;
use tender_core::error::ErrorKind;
use tender_core::fee_limit::MaxRoutingFee;
use tender_core::network::Network;
use tender_core::scan::{
    Destination, InvoiceCurrency, Payable, RetrySet, ScanError, destination,
    payable_from_destination,
};
use tender_core::send::{self, Amount, AmountError, Fit, SendAllError, SendAllPlan};
use tender_ldk_engine::lightning::events::PaymentFailureReason;
use tender_ldk_engine::lightning::ln::channelmanager::PaymentId;
use tender_ldk_engine::lightning::routing::router::RouteParametersConfig;
use tender_ldk_engine::lightning_invoice::Currency;
use tender_ldk_engine::lightning_types::payment::PaymentHash;
use tender_ldk_engine::payment::{
    FailureProvenance, PaymentDirection, PaymentHashLookup, PaymentRecord, PaymentStatus,
};
use tender_ldk_engine::{FailStop, Node, NodeError};
use tokio::runtime::Handle;
use tokio::task::{JoinError, JoinHandle};

use crate::activity;
use crate::activity_store::ActivityStore;
use crate::channels::payment_limit;
use crate::{Channels, RgsUrl, Wallet, joined};

/// Why LDK gave up on a payment, as it said, if it said.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Reason(SendFailure);

impl Reason {
    pub(crate) fn from_ldk(reason: Option<PaymentFailureReason>) -> Self {
        Self(SendFailure::from(reason))
    }

    pub const fn as_send_failure(self) -> SendFailure {
        self.0
    }

    /// The reason's name, in `snake_case`; `unknown` where LDK gave none.
    pub const fn code(&self) -> &'static str {
        self.0.code()
    }

    pub(crate) const fn to_ldk_failure_reason(self) -> Option<PaymentFailureReason> {
        match self.0 {
            SendFailure::BlindedPathCreationFailed => {
                Some(PaymentFailureReason::BlindedPathCreationFailed)
            }
            SendFailure::InvoiceRequestExpired => Some(PaymentFailureReason::InvoiceRequestExpired),
            SendFailure::InvoiceRequestRejected => {
                Some(PaymentFailureReason::InvoiceRequestRejected)
            }
            SendFailure::PaymentExpired => Some(PaymentFailureReason::PaymentExpired),
            SendFailure::RecipientRejected => Some(PaymentFailureReason::RecipientRejected),
            SendFailure::RetriesExhausted => Some(PaymentFailureReason::RetriesExhausted),
            SendFailure::RouteNotFound => Some(PaymentFailureReason::RouteNotFound),
            SendFailure::UnexpectedError => Some(PaymentFailureReason::UnexpectedError),
            SendFailure::Unknown => None,
            SendFailure::UnknownRequiredFeatures => {
                Some(PaymentFailureReason::UnknownRequiredFeatures)
            }
            SendFailure::UserAbandoned => Some(PaymentFailureReason::UserAbandoned),
        }
    }
}

impl From<Reason> for SendFailure {
    fn from(reason: Reason) -> Self {
        reason.0
    }
}

impl From<SendFailure> for Reason {
    fn from(failure: SendFailure) -> Self {
        Self(failure)
    }
}

/// Text that is not the name of a [`Reason`].
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[error("{0:?} is not a reason LDK gives for a failed send")]
pub struct NotReason(pub String);

/// The reason named by its [`Reason::code`], which is its record form.
impl FromStr for Reason {
    type Err = NotReason;

    fn from_str(code: &str) -> Result<Self, NotReason> {
        code.parse::<SendFailure>()
            .map(Self)
            .map_err(|NotSendFailure(s)| NotReason(s))
    }
}

/// Parsing the text to pay off the async worker threads failed.
#[derive(Debug, thiserror::Error)]
pub enum ParseInvoiceError {
    #[error("parsing the text to pay: the clock is before the Unix epoch")]
    Clock(#[source] SystemTimeError),
    /// The text expired, but the send to the invoice it pays is pending or succeeded.
    #[error(
        "the text to pay has expired, and the send to its invoice, payment {payment_hash}, is \
         already {state}"
    )]
    Duplicate {
        payment_hash: PaymentHash,
        state: SendState,
        #[source]
        expired: Box<ScanError>,
    },
    #[error(transparent)]
    Scan(ScanError),
    /// The text expired, and another invoice it names has a pending or succeeded send.
    #[error(
        "the text to pay, for payment {pays}, has expired, and it also names payment {sent}, \
         whose send is already {state}"
    )]
    SentToAnother {
        pays: PaymentHash,
        sent: PaymentHash,
        state: SendState,
        #[source]
        expired: Box<ScanError>,
    },
    #[error("parsing the text to pay: the runtime shut down")]
    Shutdown(#[source] JoinError),
    /// The text expired, and reading whether the wallet sent to an invoice it names failed.
    #[error("{expired}, and reading whether the wallet sent to an invoice it names failed")]
    Unchecked {
        expired: ScanError,
        #[source]
        source: Box<PayError>,
    },
}

impl ParseInvoiceError {
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::Clock(_) => ErrorKind::Internal,
            Self::Duplicate { .. } | Self::SentToAnother { .. } => ErrorKind::State,
            Self::Scan(error) => error.kind(),
            Self::Shutdown(_) => ErrorKind::Transient,
            Self::Unchecked { source, .. } => source.kind(),
        }
    }
}

async fn parse_on<T: Send + 'static>(
    runtime: &Handle,
    parse: impl FnOnce(Duration) -> Result<T, ScanError> + Send + 'static,
    now: impl FnOnce() -> Result<Duration, SystemTimeError> + Send + 'static,
) -> Result<T, ParseInvoiceError> {
    joined(runtime.spawn_blocking(move || {
        let now = now().map_err(ParseInvoiceError::Clock)?;
        parse(now).map_err(ParseInvoiceError::Scan)
    }))
    .await
    .map_err(ParseInvoiceError::Shutdown)?
}

async fn parse_destination_on(
    runtime: &Handle,
    network: Network,
    raw: String,
    now: impl FnOnce() -> Result<Duration, SystemTimeError> + Send + 'static,
) -> Result<Destination, ParseInvoiceError> {
    parse_on(runtime, move |now| destination(&raw, network, now), now).await
}

async fn parse_invoice_on(
    runtime: &Handle,
    network: Network,
    raw: String,
    now: impl FnOnce() -> Result<Duration, SystemTimeError> + Send + 'static,
) -> Result<Payable, ParseInvoiceError> {
    parse_on(
        runtime,
        move |now| {
            let input = raw.trim();
            let dest = destination(input, network, now)?;
            payable_from_destination(input, dest)
        },
        now,
    )
    .await
}

#[derive(Debug, thiserror::Error)]
pub enum PayError {
    #[error(
        "the invoice for payment {payment_hash} names {invoice}, so a send to it names no \
         amount; {given} was named"
    )]
    AmountGiven {
        payment_hash: PaymentHash,
        invoice: Msat,
        given: Msat,
    },
    #[error("the invoice for payment {payment_hash} names no amount, and the send named none")]
    AmountMissing { payment_hash: PaymentHash },
    /// Refused before the node is asked, so nothing is recorded.
    #[error(
        "sending {amount} for payment {payment_hash}: that is over the {limit} one payment can \
         carry now, routing fees included"
    )]
    AmountOverLimit {
        payment_hash: PaymentHash,
        amount: Msat,
        limit: Msat,
    },
    #[error("the invoice for payment {payment_hash} names no amount, and the send named zero")]
    AmountZero { payment_hash: PaymentHash },
    #[error("payment {payment_hash} is already {state}")]
    Duplicate {
        payment_hash: PaymentHash,
        state: SendState,
    },
    #[error("sending payment {payment_hash} within {max_fee}: another send to it already exists")]
    DuplicateRaced {
        payment_hash: PaymentHash,
        max_fee: MaxRoutingFee,
        #[source]
        source: NodeError,
    },
    #[error("the invoice for payment {payment_hash} has expired")]
    Expired { payment_hash: PaymentHash },
    /// The node refuses every send until a new start (spec 01, Failure modes).
    #[error("sending payment {payment_hash}")]
    FailStopped {
        payment_hash: PaymentHash,
        #[source]
        stop: Box<FailStop>,
    },
    #[error("no channel to send payment {payment_hash} over; receive first")]
    NoChannel { payment_hash: PaymentHash },
    #[error(
        "sending payment {payment_hash} within {max_fee}: no route on the invoice's route hints \
         alone, and no snapshot of the network from {rgs_url}"
    )]
    NoSnapshot {
        payment_hash: PaymentHash,
        max_fee: MaxRoutingFee,
        rgs_url: RgsUrl,
        #[source]
        source: NodeError,
    },
    #[error("payment {payment_hash}: the node is not running")]
    NotRunning {
        payment_hash: PaymentHash,
        #[source]
        source: NodeError,
    },
    #[error(
        "the invoice for payment {payment_hash} is of BOLT 11 currency {currency}, not of \
         {network}, the wallet's network"
    )]
    OtherNetwork {
        payment_hash: PaymentHash,
        currency: InvoiceCurrency,
        network: Network,
    },
    #[error("payment {payment_hash} is to an invoice this wallet made")]
    OwnInvoice { payment_hash: PaymentHash },
    #[error("reading payment {payment_hash}")]
    Payment {
        payment_hash: PaymentHash,
        #[source]
        source: NodeError,
    },
    #[error("reading payment {payment_hash}: the runtime shut down")]
    ReadShutdown {
        payment_hash: PaymentHash,
        #[source]
        source: JoinError,
    },
    /// The node's store failed before the send was handed to LDK, so nothing is in flight.
    #[error("sending payment {payment_hash} within {max_fee}: the node's store failed")]
    RecordFailed {
        payment_hash: PaymentHash,
        max_fee: MaxRoutingFee,
        #[source]
        source: NodeError,
    },
    /// The node refused the send as it began; for no route, LDK does not say which limit.
    #[error("sending payment {payment_hash} within {max_fee}")]
    Send {
        payment_hash: PaymentHash,
        max_fee: MaxRoutingFee,
        #[source]
        source: NodeError,
    },
    /// The node found no route, and the amount with the routing-fee limit is over the most one
    /// payment can carry, so either limit may be why.
    #[error(
        "sending {amount} for payment {payment_hash} within {max_fee}: no route, and the amount \
         with its routing-fee limit is over the {limit} one payment can carry now"
    )]
    SendOverLimit {
        payment_hash: PaymentHash,
        amount: Msat,
        max_fee: MaxRoutingFee,
        limit: Msat,
        #[source]
        source: NodeError,
    },
    /// Another invoice the text names has a pending or succeeded send, so the text is answered
    /// with that send, not paid.
    #[error(
        "{input:?} pays payment {pays}, and it also names payment {sent}, whose send is already \
         {state}"
    )]
    SentToAnother {
        input: String,
        pays: PaymentHash,
        sent: PaymentHash,
        state: SendState,
    },
    #[error("sending payment {payment_hash}: the runtime shut down")]
    Shutdown {
        payment_hash: PaymentHash,
        #[source]
        source: JoinError,
    },
    #[error(
        "the channel to the LSP was not usable within {waited:?} to send payment {payment_hash}"
    )]
    Unusable {
        payment_hash: PaymentHash,
        waited: Duration,
    },
}

impl PayError {
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::AmountGiven { .. }
            | Self::AmountMissing { .. }
            | Self::AmountOverLimit { .. }
            | Self::AmountZero { .. }
            | Self::Expired { .. }
            | Self::OtherNetwork { .. }
            | Self::OwnInvoice { .. }
            | Self::Send { .. }
            | Self::SendOverLimit { .. } => ErrorKind::Rule,
            Self::Duplicate { .. }
            | Self::DuplicateRaced { .. }
            | Self::NoChannel { .. }
            | Self::SentToAnother { .. } => ErrorKind::State,
            Self::Payment { .. } | Self::RecordFailed { .. } => ErrorKind::Internal,
            Self::FailStopped { .. }
            | Self::NoSnapshot { .. }
            | Self::NotRunning { .. }
            | Self::ReadShutdown { .. }
            | Self::Shutdown { .. }
            | Self::Unusable { .. } => ErrorKind::Transient,
        }
    }
}

/// Why no send of everything to an amountless invoice was sized. Nothing was sent.
#[derive(Debug, thiserror::Error)]
pub enum Bolt11SendAllError {
    #[error(
        "the invoice for payment {payment_hash} names {invoice}, so a send to it cannot send \
         everything"
    )]
    AmountGiven {
        payment_hash: PaymentHash,
        invoice: Msat,
    },
    #[error("no channel is usable to send payment {payment_hash} over now")]
    NoUsableChannel { payment_hash: PaymentHash },
    /// What [`Wallet::send`] would answer: an earlier send, another network or a failed store.
    #[error(transparent)]
    Refused(#[from] PayError),
    #[error("sizing a send of everything for payment {payment_hash}")]
    SendAll {
        payment_hash: PaymentHash,
        #[source]
        source: SendAllError,
    },
}

impl Bolt11SendAllError {
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::AmountGiven { .. } | Self::SendAll { .. } => ErrorKind::Rule,
            Self::NoUsableChannel { .. } => ErrorKind::Transient,
            Self::Refused(error) => error.kind(),
        }
    }
}

/// A send of everything to the invoice of `payment_hash`, which names `invoiced`, under
/// `max_fee`. An earlier send `records` hold answers before the balance is read, as that send may
/// be what emptied it.
async fn send_all_plan<F, Fut>(
    input: &str,
    payment_hash: PaymentHash,
    invoiced: Option<Msat>,
    max_fee: Option<MaxRoutingFee>,
    records: F,
    limit: impl FnOnce() -> Option<Msat>,
) -> Result<SendAllPlan, Bolt11SendAllError>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<Records, PayError>>,
{
    if let Some(invoice) = invoiced {
        return Err(Bolt11SendAllError::AmountGiven {
            payment_hash,
            invoice,
        });
    }
    attempt(input, &records().await?)?;
    let limit = limit().ok_or(Bolt11SendAllError::NoUsableChannel { payment_hash })?;
    send::send_all_amount(limit, max_fee, None).map_err(|source| Bolt11SendAllError::SendAll {
        payment_hash,
        source,
    })
}

/// Whether a send is the first to its invoice or tries a failed one again.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Attempt {
    Again,
    First,
}

/// How a preflighted send fits the most one payment can carry; one over it alone is refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PreflightFit {
    Fits,
    /// The amount fits, but not with its whole routing-fee limit.
    OverWithFee,
}

/// The most one payment can carry now, and how the send fits within it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PreflightHeadroom {
    pub fit: PreflightFit,
    pub limit: Msat,
}

/// What [`Wallet::preflight_send`] found about the send's amount; a `None` limit or headroom
/// means no channel is usable now.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PreflightDetail {
    /// Neither the invoice nor the caller named an amount.
    Amountless { limit: Option<Msat> },
    Sized {
        amount: Msat,
        headroom: Option<PreflightHeadroom>,
        max_fee: MaxRoutingFee,
    },
}

/// A send that passed [`Wallet::preflight_send`]'s checks.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SendPreflight {
    pub attempt: Attempt,
    pub detail: PreflightDetail,
}

/// What a dry run of the router found for a send.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RoutingFeeEstimate {
    /// A route within `max_fee`, and its total routing fee.
    Estimated { fee: Msat, max_fee: MaxRoutingFee },
    /// No route on the invoice's route hints alone, with no snapshot of the network applied.
    NoSnapshot { max_fee: MaxRoutingFee },
    /// No channel is usable now.
    NoUsableChannel { max_fee: MaxRoutingFee },
    /// No route within `max_fee`; `limit` is the most one payment can carry, if any channel is
    /// still usable.
    RouteNotFound {
        limit: Option<Msat>,
        max_fee: MaxRoutingFee,
    },
}

/// Why a routing fee could not be estimated.
#[derive(Debug, thiserror::Error)]
pub enum RoutingFeeError {
    #[error(
        "the invoice for payment {payment_hash} names {invoice}, so an estimate for it names no \
         amount; {given} was named"
    )]
    AmountGiven {
        payment_hash: PaymentHash,
        invoice: Msat,
        given: Msat,
    },
    #[error("the invoice for payment {payment_hash} names no amount, and the estimate named none")]
    AmountMissing { payment_hash: PaymentHash },
    #[error("the invoice for payment {payment_hash} names no amount, and the estimate named zero")]
    AmountZero { payment_hash: PaymentHash },
    #[error("estimating the routing fee for payment {payment_hash}")]
    FailStopped {
        payment_hash: PaymentHash,
        #[source]
        stop: Box<FailStop>,
    },
    #[error("estimating the routing fee for payment {payment_hash}: the node is not running")]
    NotRunning {
        payment_hash: PaymentHash,
        #[source]
        source: NodeError,
    },
    #[error(
        "the invoice for payment {payment_hash} is of BOLT 11 currency {currency}, not of \
         {network}, the wallet's network"
    )]
    OtherNetwork {
        payment_hash: PaymentHash,
        currency: InvoiceCurrency,
        network: Network,
    },
    #[error("estimating the routing fee for payment {payment_hash}: the runtime shut down")]
    Shutdown {
        payment_hash: PaymentHash,
        #[source]
        source: JoinError,
    },
    #[error("estimating the routing fee for {amount} of payment {payment_hash} within {max_fee}")]
    Unexpected {
        amount: Msat,
        max_fee: MaxRoutingFee,
        payment_hash: PaymentHash,
        #[source]
        source: NodeError,
    },
}

impl RoutingFeeError {
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::AmountGiven { .. }
            | Self::AmountMissing { .. }
            | Self::AmountZero { .. }
            | Self::OtherNetwork { .. } => ErrorKind::Rule,
            Self::FailStopped { .. } | Self::NotRunning { .. } | Self::Shutdown { .. } => {
                ErrorKind::Transient
            }
            Self::Unexpected { .. } => ErrorKind::Internal,
        }
    }
}

/// Where a send is in its life: pending, then succeeded or failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SendState {
    /// Why its latest attempt failed, as the node recorded it; `None` if older code failed it and
    /// left no reason.
    Failed {
        reason: Option<Reason>,
    },
    Pending,
    /// Its fee is unknown for a payment LDK abandoned and saw claimed before it tracked the fee.
    Succeeded {
        fee: Option<Msat>,
    },
}

impl fmt::Display for SendState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Failed { .. } => "failed",
            Self::Pending => "pending",
            Self::Succeeded { .. } => "succeeded",
        })
    }
}

/// A send to an invoice, every attempt at it one.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Payment {
    pub payment_hash: PaymentHash,
    pub amount: Option<Msat>,
    pub state: SendState,
}

/// What the node's store holds under an invoice's payment ID.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Record {
    /// A payment received to an invoice this wallet made.
    Inbound,
    Nothing,
    Sent(Payment),
}

fn record(payment_hash: PaymentHash, stored: Option<&PaymentRecord>) -> Record {
    match stored {
        None => Record::Nothing,
        Some(PaymentRecord { details, .. }) if details.direction == PaymentDirection::Inbound => {
            Record::Inbound
        }
        Some(PaymentRecord { details, failure }) => Record::Sent(Payment {
            payment_hash,
            amount: details.amount_msat.map(Msat),
            state: match details.status {
                PaymentStatus::Failed => SendState::Failed {
                    reason: match failure {
                        Some(FailureProvenance::Recorded(reason)) => {
                            Some(Reason::from_ldk(*reason))
                        }
                        Some(FailureProvenance::Legacy) | None => None,
                    },
                },
                PaymentStatus::Pending => SendState::Pending,
                PaymentStatus::Succeeded => SendState::Succeeded {
                    fee: details.fee_paid_msat.map(Msat),
                },
            },
        }),
    }
}

/// Refuses an invoice of `invoice_currency` unless it is `network`'s; LDK takes a Simnet invoice
/// as regtest's and refuses one only after the node reads its store (spec 01, External evidence).
fn on_network(
    payment_hash: PaymentHash,
    network: Network,
    invoice_currency: Currency,
) -> Result<(), PayError> {
    match other_network(network, invoice_currency) {
        None => Ok(()),
        Some(currency) => Err(PayError::OtherNetwork {
            payment_hash,
            currency,
            network,
        }),
    }
}

/// The currency of an invoice that is not `network`'s.
fn other_network(network: Network, invoice_currency: Currency) -> Option<InvoiceCurrency> {
    Some(InvoiceCurrency::from(invoice_currency))
        .filter(|currency| *currency != InvoiceCurrency::from(network))
}

/// What the store holds for each hash of a text's [`RetrySet`].
#[derive(Clone, Debug, Eq, PartialEq)]
struct Records {
    chosen: (PaymentHash, Record),
    others: Vec<(PaymentHash, Record)>,
}

impl Records {
    /// Only for the chosen invoice does a receive hide a send: a send to any other one may be
    /// what the text already paid.
    fn from_lookups(
        (chosen, lookup): (PaymentHash, &PaymentHashLookup),
        others: &[(PaymentHash, PaymentHashLookup)],
    ) -> Self {
        let sent = |payment_hash, lookup: &PaymentHashLookup| {
            record(payment_hash, lookup.outbound.as_ref())
        };
        let chosen_record = if lookup.has_inbound {
            Record::Inbound
        } else {
            sent(chosen, lookup)
        };
        Self {
            chosen: (chosen, chosen_record),
            others: others
                .iter()
                .map(|(other, lookup)| (*other, sent(*other, lookup)))
                .collect(),
        }
    }
}

/// How a send of text `input` whose hashes hold `records` may begin: refused for the wallet's
/// own invoice, then answered with the first pending or succeeded send, the chosen one's first.
fn attempt(input: &str, records: &Records) -> Result<Attempt, PayError> {
    let (payment_hash, chosen) = records.chosen;
    let unsent = match chosen {
        Record::Inbound => return Err(PayError::OwnInvoice { payment_hash }),
        Record::Nothing => Attempt::First,
        Record::Sent(Payment { state, .. }) => match state {
            SendState::Failed { .. } => Attempt::Again,
            SendState::Pending | SendState::Succeeded { .. } => {
                return Err(PayError::Duplicate {
                    payment_hash,
                    state,
                });
            }
        },
    };
    let earlier = records
        .others
        .iter()
        .find_map(|&(sent, record)| match record {
            Record::Inbound | Record::Nothing => None,
            Record::Sent(Payment { state, .. }) => match state {
                SendState::Failed { .. } => None,
                SendState::Pending | SendState::Succeeded { .. } => Some((sent, state)),
            },
        });
    match earlier {
        None => Ok(unsent),
        Some((sent, state)) => Err(PayError::SentToAnother {
            input: input.to_string(),
            pays: payment_hash,
            sent,
            state,
        }),
    }
}

/// What text `input`, refused as `expired`, answers given what the store holds for its hashes:
/// the pending or succeeded send a retry repeats, if any.
fn expired_or_sent(input: &str, records: &Records, expired: ScanError) -> ParseInvoiceError {
    match attempt(input, records) {
        Err(PayError::Duplicate {
            payment_hash,
            state,
        }) => ParseInvoiceError::Duplicate {
            payment_hash,
            state,
            expired: Box::new(expired),
        },
        Err(PayError::SentToAnother {
            pays, sent, state, ..
        }) => ParseInvoiceError::SentToAnother {
            pays,
            sent,
            state,
            expired: Box::new(expired),
        },
        Ok(_) | Err(_) => ParseInvoiceError::Scan(expired),
    }
}

fn snapshot_applied(node: &Node) -> bool {
    node.status().latest_rgs_snapshot_timestamp.is_some()
}

fn amount_refused(payment_hash: PaymentHash, error: AmountError) -> PayError {
    match error {
        AmountError::Given { invoice, given } => PayError::AmountGiven {
            payment_hash,
            invoice,
            given,
        },
        AmountError::Missing => PayError::AmountMissing { payment_hash },
        AmountError::Zero => PayError::AmountZero { payment_hash },
    }
}

fn estimate_amount_refused(payment_hash: PaymentHash, error: AmountError) -> RoutingFeeError {
    match error {
        AmountError::Given { invoice, given } => RoutingFeeError::AmountGiven {
            payment_hash,
            invoice,
            given,
        },
        AmountError::Missing => RoutingFeeError::AmountMissing { payment_hash },
        AmountError::Zero => RoutingFeeError::AmountZero { payment_hash },
    }
}

/// The routing parameters of a send and of its estimate, which must not differ.
fn route_parameters_config(max_fee: MaxRoutingFee) -> RouteParametersConfig {
    RouteParametersConfig {
        max_total_routing_fee_msat: Some(max_fee.0.0),
        ..RouteParametersConfig::default()
    }
}

/// What the node is asked to send.
#[derive(Clone, Copy, Debug)]
struct Asked {
    payment_hash: PaymentHash,
    amount: Msat,
    max_fee: MaxRoutingFee,
}

/// Refuses a send no route can carry, unless `records`, read after `limit`, hold a send that text
/// `input` repeats, which may be what lowered the limit. With no `limit`, no channel is usable
/// any more, which is the node's to refuse.
async fn within_limit<F, Fut>(
    input: &str,
    asked: Asked,
    limit: Option<Msat>,
    records: F,
) -> Result<(), PayError>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<Records, PayError>>,
{
    let Asked {
        payment_hash,
        amount,
        max_fee,
    } = asked;
    match limit {
        Some(limit) if send::fit(amount, max_fee, limit) == Fit::Over => {
            attempt(input, &records().await?)?;
            Err(PayError::AmountOverLimit {
                payment_hash,
                amount,
                limit,
            })
        }
        None | Some(_) => Ok(()),
    }
}

/// The preflight's detail for a send of `sized`'s amount and fee limit, or of no named amount.
fn preflight_detail(
    payment_hash: PaymentHash,
    sized: Option<(Msat, MaxRoutingFee)>,
    limit: Option<Msat>,
) -> Result<PreflightDetail, PayError> {
    let Some((amount, max_fee)) = sized else {
        return Ok(PreflightDetail::Amountless { limit });
    };
    let headroom = limit
        .map(|limit| {
            let fit = match send::fit(amount, max_fee, limit) {
                Fit::Fits => PreflightFit::Fits,
                Fit::Over => {
                    return Err(PayError::AmountOverLimit {
                        payment_hash,
                        amount,
                        limit,
                    });
                }
                Fit::OverWithFee => PreflightFit::OverWithFee,
            };
            Ok(PreflightHeadroom { fit, limit })
        })
        .transpose()?;
    Ok(PreflightDetail::Sized {
        amount,
        headroom,
        max_fee,
    })
}

/// The estimate the node's dry run `outcome` answers; `had_snapshot` is read before it, and
/// `limit_after` and `fail_stop` after it.
fn classify_fee_estimate(
    asked: Asked,
    outcome: Result<u64, NodeError>,
    had_snapshot: bool,
    limit_after: Option<Msat>,
    fail_stop: Option<FailStop>,
) -> Result<RoutingFeeEstimate, RoutingFeeError> {
    let Asked {
        payment_hash,
        amount,
        max_fee,
    } = asked;
    match (outcome, fail_stop) {
        (Err(NodeError::FailStopped | NodeError::NotRunning), Some(stop)) => {
            Err(RoutingFeeError::FailStopped {
                payment_hash,
                stop: Box::new(stop),
            })
        }
        (Err(source @ NodeError::NotRunning), None) => Err(RoutingFeeError::NotRunning {
            payment_hash,
            source,
        }),
        (Err(NodeError::RouteNotFound), _) if had_snapshot => {
            Ok(RoutingFeeEstimate::RouteNotFound {
                limit: limit_after,
                max_fee,
            })
        }
        (Err(NodeError::RouteNotFound), _) => Ok(RoutingFeeEstimate::NoSnapshot { max_fee }),
        (Err(source), _) => Err(RoutingFeeError::Unexpected {
            amount,
            max_fee,
            payment_hash,
            source,
        }),
        (Ok(fee), _) => Ok(RoutingFeeEstimate::Estimated {
            fee: Msat(fee),
            max_fee,
        }),
    }
}

/// Translates the node's refusal of a send into the library's error; `sync_failure` is why a
/// first snapshot could not be synced from `rgs_url`, if none is applied, and `limit`, the most
/// one payment can carry, and `fail_stop`, the node's [`Node::fail_stop`], are read after the
/// refusal.
fn refused(
    asked: Asked,
    rgs_url: &RgsUrl,
    sync_failure: Option<NodeError>,
    limit: Option<Msat>,
    fail_stop: Option<FailStop>,
    source: NodeError,
) -> PayError {
    let Asked {
        payment_hash,
        amount,
        max_fee,
    } = asked;
    let over = limit.filter(|limit| send::fit(amount, max_fee, *limit) != Fit::Fits);
    match (source, sync_failure, fail_stop) {
        (source @ NodeError::DuplicatePayment, _, _) => PayError::DuplicateRaced {
            payment_hash,
            max_fee,
            source,
        },
        // Unreachable with no cause: the fork answers FailStopped only once its `OnceLock` holds
        // one (`c7cb3aa` `src/fail_stop.rs:224-230`, `:241-243`; `src/lib.rs:1128-1130`).
        (NodeError::FailStopped, _, Some(stop)) => PayError::FailStopped {
            payment_hash,
            stop: Box::new(stop),
        },
        (source @ NodeError::NotRunning, _, _) => PayError::NotRunning {
            payment_hash,
            source,
        },
        (source @ NodeError::PersistenceFailed, _, _) => PayError::RecordFailed {
            payment_hash,
            max_fee,
            source,
        },
        (NodeError::RouteNotFound, Some(sync_failure), _) => PayError::NoSnapshot {
            payment_hash,
            max_fee,
            rgs_url: rgs_url.clone(),
            source: sync_failure,
        },
        (source, _, _) => match over {
            Some(limit) if source == NodeError::RouteNotFound => PayError::SendOverLimit {
                payment_hash,
                amount,
                max_fee,
                limit,
                source,
            },
            None | Some(_) => PayError::Send {
                payment_hash,
                max_fee,
                source,
            },
        },
    }
}

/// The channel's outcome once a send has waited.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AfterWait {
    None,
    Unusable { waited: Duration },
    Usable,
}

/// Whether a send waited for a channel or a first snapshot, and the channel's outcome if so.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Waits {
    /// The channel was usable at once and no snapshot was awaited.
    NoWait,
    Waited(AfterWait),
}

/// After a wait, what `records` hold wins over the channel's outcome, which wins over expiry.
async fn after_waits<F, Fut>(
    input: &str,
    payment_hash: PaymentHash,
    waits: Waits,
    initial: Attempt,
    is_expired: impl FnOnce() -> bool,
    records: F,
) -> Result<Attempt, PayError>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<Records, PayError>>,
{
    let channel = match waits {
        Waits::NoWait => return Ok(initial),
        Waits::Waited(channel) => channel,
    };
    let attempt = attempt(input, &records().await?)?;
    match channel {
        AfterWait::None => Err(PayError::NoChannel { payment_hash }),
        AfterWait::Unusable { waited } => Err(PayError::Unusable {
            payment_hash,
            waited,
        }),
        AfterWait::Usable if is_expired() => Err(PayError::Expired { payment_hash }),
        AfterWait::Usable => Ok(attempt),
    }
}

async fn check_expired_with<T>(
    parsed: Result<T, ParseInvoiceError>,
    read_records: impl AsyncFnOnce(&RetrySet) -> Result<Records, PayError>,
) -> Result<T, ParseInvoiceError> {
    match parsed {
        Err(ParseInvoiceError::Scan(ScanError::Expired {
            input,
            retry_set,
            expires_at,
            now,
        })) => {
            let records = read_records(&retry_set).await;
            let expired = ScanError::Expired {
                input: input.clone(),
                retry_set,
                expires_at,
                now,
            };
            Err(match records {
                Ok(records) => expired_or_sent(&input, &records, expired),
                Err(source) => ParseInvoiceError::Unchecked {
                    expired,
                    source: Box::new(source),
                },
            })
        }
        parsed => parsed,
    }
}

impl Wallet {
    /// What the store holds under the payment ID LDK Node gives a send to each invoice of
    /// `retry_set`, refused first once the node has fail-stopped: it then refuses every send,
    /// whichever invoice the text chooses.
    async fn records(&self, retry_set: &RetrySet) -> Result<Records, PayError> {
        let chosen = retry_set.chosen();
        if let Some(stop) = self.node.fail_stop() {
            return Err(PayError::FailStopped {
                payment_hash: chosen,
                stop: Box::new(stop),
            });
        }
        let others: Vec<PaymentHash> = retry_set.hashes().skip(1).collect();
        self.blocking(move |node| {
            let read = |payment_hash: PaymentHash| {
                node.payment_by_hash(&payment_hash)
                    .map_err(|source| PayError::Payment {
                        payment_hash,
                        source,
                    })
            };
            let chosen_lookup = read(chosen)?;
            let others = others
                .into_iter()
                .map(|other| read(other).map(|lookup| (other, lookup)))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Records::from_lookups((chosen, &chosen_lookup), &others))
        })
        .await
        .map_err(|source| PayError::ReadShutdown {
            payment_hash: chosen,
            source,
        })?
    }

    /// Syncs a first snapshot of the network on the blocking pool; why it failed, if it left none.
    fn sync_first_snapshot(&self) -> JoinHandle<Option<NodeError>> {
        let node = Arc::clone(&self.node);
        self.runtime.spawn_blocking(move || {
            // A sync can apply one and then fail fetching what changed since.
            node.sync_rgs()
                .err()
                .filter(|error| *error != NodeError::NotRunning && !snapshot_applied(&node))
        })
    }

    async fn check_expired<T>(
        &self,
        parsed: Result<T, ParseInvoiceError>,
    ) -> Result<T, ParseInvoiceError> {
        check_expired_with(parsed, async |retry_set| self.records(retry_set).await).await
    }

    /// The destination that text a payer scanned or pasted names (BOLT11 invoice, on-chain
    /// address, or LNURL-pay target), parsed on the blocking pool by
    /// [`tender_core::scan::destination`] for the wallet's network at the wall clock's time.
    ///
    /// # Errors
    ///
    /// The text does not parse as a destination for the wallet's network, the clock is before the
    /// Unix epoch, or the runtime shuts down. Text holding an expired BOLT11 is instead answered
    /// with a pending or succeeded send to an invoice it names, as [`Wallet::parse_invoice`] does,
    /// and unchecked if the store cannot be read to tell.
    pub async fn parse_destination(&self, raw: String) -> Result<Destination, ParseInvoiceError> {
        let parsed = parse_destination_on(&self.runtime, self.network, raw, || {
            SystemTime::now().duration_since(UNIX_EPOCH)
        })
        .await;
        self.check_expired(parsed).await
    }

    /// The BOLT11 invoice that text a payer scanned or pasted pays, with that text and its
    /// retry set, parsed on the blocking pool by [`tender_core::scan::destination`] and projected
    /// with [`tender_core::scan::payable_from_destination`] for the wallet's network at the wall
    /// clock's time.
    ///
    /// # Errors
    ///
    /// The text holds no BOLT11 invoice the wallet can pay, the clock is before the Unix epoch,
    /// or the runtime shuts down. Text refused as expired is instead answered with a pending or
    /// succeeded send to an invoice it names, as [`Wallet::send`] would answer it, and unchecked
    /// if the store cannot be read to tell.
    pub async fn parse_invoice(&self, raw: String) -> Result<Payable, ParseInvoiceError> {
        let parsed = parse_invoice_on(&self.runtime, self.network, raw, || {
            SystemTime::now().duration_since(UNIX_EPOCH)
        })
        .await;
        self.check_expired(parsed).await
    }

    /// The send to the invoice for `payment_hash`, its amount and why its latest attempt failed
    /// from one lookup in the node's store; `None` if the wallet sent none.
    ///
    /// # Errors
    ///
    /// The node's payment store cannot be read.
    pub async fn payment(&self, payment_hash: PaymentHash) -> Result<Option<Payment>, PayError> {
        let lookup = self
            .node
            .payment_by_hash_async(&payment_hash)
            .await
            .map_err(|source| PayError::Payment {
                payment_hash,
                source,
            })?;
        match record(payment_hash, lookup.outbound.as_ref()) {
            Record::Inbound | Record::Nothing => Ok(None),
            Record::Sent(payment) => Ok(Some(payment)),
        }
    }

    /// What [`Wallet::send`] would answer now, without waiting, syncing or recording anything.
    /// It is advisory: `send` checks again. An amountless invoice may be preflighted with no
    /// `amount`.
    ///
    /// # Errors
    ///
    /// As [`Wallet::send`], for what it refuses before it asks the node; a channel that is not
    /// usable yet is no error.
    pub async fn preflight_send(
        &self,
        payable: &Payable,
        amount: Option<Msat>,
        max_fee: Option<MaxRoutingFee>,
    ) -> Result<SendPreflight, PayError> {
        let invoice = payable.invoice();
        let payment_hash = invoice.payment_hash();
        on_network(payment_hash, self.network, invoice.currency())?;
        let attempt = attempt(payable.input(), &self.records(payable.retry_set()).await?)?;
        let sized = match (invoice.amount_milli_satoshis().map(Msat), amount) {
            (None, None) => None,
            (invoiced, given) => {
                let amount = send::amount(invoiced, given)
                    .map_err(|error| amount_refused(payment_hash, error))?
                    .into();
                let max_fee = MaxRoutingFee::resolve(max_fee, self.max_routing_fee, amount);
                Some((amount, max_fee))
            }
        };
        if invoice.is_expired() {
            return Err(PayError::Expired { payment_hash });
        }
        if self.lsp_channels().is_empty() {
            return Err(PayError::NoChannel { payment_hash });
        }
        let limit = payment_limit(&self.node.list_channels());
        if let Some((amount, max_fee)) = sized {
            let asked = Asked {
                payment_hash,
                amount,
                max_fee,
            };
            within_limit(payable.input(), asked, limit, || {
                self.records(payable.retry_set())
            })
            .await?;
        }
        let detail = preflight_detail(payment_hash, sized, limit)?;
        Ok(SendPreflight { attempt, detail })
    }

    /// The routing fee a send would pay now, from a dry run of the router that sends, syncs and
    /// records nothing. It checks neither expiry nor earlier sends, as
    /// [`Wallet::preflight_send`] does.
    ///
    /// # Errors
    ///
    /// The node has fail-stopped or is not running, the invoice is of another network, the
    /// amount is named where the invoice names its own or missing or zero where it names none,
    /// the node answers unexpectedly, or the runtime shuts down.
    pub async fn estimate_routing_fee(
        &self,
        payable: &Payable,
        amount: Option<Msat>,
        max_fee: Option<MaxRoutingFee>,
    ) -> Result<RoutingFeeEstimate, RoutingFeeError> {
        let invoice = payable.invoice();
        let payment_hash = invoice.payment_hash();
        if let Some(stop) = self.node.fail_stop() {
            return Err(RoutingFeeError::FailStopped {
                payment_hash,
                stop: Box::new(stop),
            });
        }
        if let Some(currency) = other_network(self.network, invoice.currency()) {
            return Err(RoutingFeeError::OtherNetwork {
                payment_hash,
                currency,
                network: self.network,
            });
        }
        let amount = send::amount(invoice.amount_milli_satoshis().map(Msat), amount)
            .map_err(|error| estimate_amount_refused(payment_hash, error))?;
        let max_fee = MaxRoutingFee::resolve(max_fee, self.max_routing_fee, amount.into());
        if payment_limit(&self.node.list_channels()).is_none() {
            return Ok(RoutingFeeEstimate::NoUsableChannel { max_fee });
        }
        let asked = Asked {
            payment_hash,
            amount: amount.into(),
            max_fee,
        };
        let invoice = invoice.clone();
        self.blocking(move |node| {
            // Read first: a snapshot landing during the dry run must not hide that it had none.
            let had_snapshot = snapshot_applied(node);
            let payments = node.bolt11_payment();
            let route = Some(route_parameters_config(max_fee));
            let outcome = match amount {
                Amount::Given(msat) => {
                    payments.estimate_routing_fee_using_amount(&invoice, msat.0, route)
                }
                Amount::Invoice(_) => payments.estimate_routing_fee(&invoice, route),
            };
            classify_fee_estimate(
                asked,
                outcome,
                had_snapshot,
                payment_limit(&node.list_channels()),
                node.fail_stop(),
            )
        })
        .await
        .map_err(|source| RoutingFeeError::Shutdown {
            payment_hash,
            source,
        })?
    }

    /// Gives the node the send through `send` and writes the feed entry of one it accepts, in one
    /// tracked task: a dropped activity write would freeze a VSS store's money-state gate.
    pub(crate) async fn hand_over_recorded(
        &self,
        payment_hash: PaymentHash,
        amount: Msat,
        send: impl FnOnce(&Node) -> Result<PaymentId, NodeError> + Send + 'static,
    ) -> Result<Result<PaymentId, NodeError>, JoinError> {
        let activity = self.activity.clone();
        let hand_offs = self.hand_offs.clone();
        let node = Arc::clone(&self.node);
        let runtime = self.runtime.clone();
        joined(self.detached.spawn_tracked(&self.runtime, async move {
            let sending = Arc::clone(&node);
            // The node is given the send with the clock its age is read from (spec 03, The balance).
            let outcome = joined(
                runtime
                    .spawn_blocking(move || hand_offs.hand_over(payment_hash, || send(&sending))),
            )
            .await?;
            if let Ok(payment_id) = outcome {
                record_handed_over(&activity, &node, payment_id, payment_hash, amount).await;
            }
            Ok(outcome)
        }))
        .await?
    }

    /// What a send of everything to `payable`'s amountless invoice would send, with routing fees
    /// held to `max_fee`, else to the configured limit, else to the default. Sends nothing: give
    /// [`Wallet::send`] the plan's amount and fee limit.
    ///
    /// # Errors
    ///
    /// The invoice names an amount or is of another network, a send to it or to another invoice
    /// its text names is pending or succeeded, it is the wallet's own, no channel is usable,
    /// there is nothing to send, the store cannot be read, or the runtime shuts down.
    pub async fn prepare_bolt11_send_all(
        &self,
        payable: &Payable,
        max_fee: Option<MaxRoutingFee>,
    ) -> Result<SendAllPlan, Bolt11SendAllError> {
        let invoice = payable.invoice();
        let payment_hash = invoice.payment_hash();
        on_network(payment_hash, self.network, invoice.currency())?;
        send_all_plan(
            payable.input(),
            payment_hash,
            invoice.amount_milli_satoshis().map(Msat),
            max_fee.or(self.max_routing_fee),
            || self.records(payable.retry_set()),
            || payment_limit(&self.node.list_channels()),
        )
        .await
    }

    /// Sends to `payable`'s invoice, naming `amount` only for an invoice that names none, with
    /// routing fees held to `max_fee`, else to the configured limit, else to the default for the
    /// amount; returns once the node has accepted the send, not once it settles. A send whose
    /// earlier attempt failed is tried again. A send the node refuses at once, for no route
    /// among others, it records as failed. With no snapshot of the network applied, it first
    /// syncs one, and sends on the invoice's route hints if that fails.
    ///
    /// # Errors
    ///
    /// The invoice is of another network, a send to it or to another invoice its text names is
    /// pending or succeeded, it is the wallet's own, the amount is named where the invoice names
    /// its own or missing or zero where it names none, the invoice has expired, there is no
    /// usable channel, the amount is over the most one payment can carry now, the record of why
    /// an earlier attempt failed cannot be removed, the node refuses the send (naming the RGS
    /// server if no snapshot could be synced), the store cannot be read, or the runtime shuts
    /// down.
    pub async fn send(
        &self,
        payable: Payable,
        amount: Option<Msat>,
        max_fee: Option<MaxRoutingFee>,
    ) -> Result<Attempt, PayError> {
        let invoice = payable.invoice();
        let payment_hash = invoice.payment_hash();
        on_network(payment_hash, self.network, invoice.currency())?;
        // Before the amount and expiry checks, so a send repeated after its invoice expired
        // still finds the one it repeats.
        let initial_attempt = attempt(payable.input(), &self.records(payable.retry_set()).await?)?;
        let amount = send::amount(invoice.amount_milli_satoshis().map(Msat), amount)
            .map_err(|error| amount_refused(payment_hash, error))?;
        let max_fee = MaxRoutingFee::resolve(max_fee, self.max_routing_fee, amount.into());
        if invoice.is_expired() {
            return Err(PayError::Expired { payment_hash });
        }
        let shutdown = |source| PayError::Shutdown {
            payment_hash,
            source,
        };
        let initial_channels = self.lsp_channels();
        if initial_channels.is_empty() {
            return Err(PayError::NoChannel { payment_hash });
        }
        // Runs while the channel is awaited, and alone if the send stops there.
        let syncing = (!snapshot_applied(&self.node)).then(|| self.sync_first_snapshot());
        // Non-empty above, so wait_channels returns None or Unusable only after polling.
        let (waits, sync_failure) = match self
            .wait_channels(initial_channels)
            .await
            .map_err(shutdown)?
        {
            Channels::None => (Waits::Waited(AfterWait::None), None),
            Channels::Unusable { waited } => (Waits::Waited(AfterWait::Unusable { waited }), None),
            Channels::Usable { waited, .. } => {
                let (sync_failure, waited_sync) = match syncing {
                    None => (None, false),
                    Some(task) => (joined(task).await.map_err(shutdown)?, true),
                };
                let waits = if waited || waited_sync {
                    Waits::Waited(AfterWait::Usable)
                } else {
                    Waits::NoWait
                };
                (waits, sync_failure)
            }
        };
        // Again, after any wait: the invoice can expire, and another send can begin.
        let attempt = after_waits(
            payable.input(),
            payment_hash,
            waits,
            initial_attempt,
            || invoice.is_expired(),
            || self.records(payable.retry_set()),
        )
        .await?;
        let limit = payment_limit(&self.node.list_channels());
        let asked = Asked {
            payment_hash,
            amount: amount.into(),
            max_fee,
        };
        within_limit(payable.input(), asked, limit, || {
            self.records(payable.retry_set())
        })
        .await?;
        let invoice = payable.into_invoice();
        let route = route_parameters_config(max_fee);
        let outcome = self
            .hand_over_recorded(payment_hash, amount.into(), move |node| {
                let payments = node.bolt11_payment();
                match amount {
                    Amount::Given(msat) => {
                        payments.send_using_amount(&invoice, msat.0, Some(route))
                    }
                    Amount::Invoice(_) => payments.send(&invoice, Some(route)),
                }
            })
            .await
            .map_err(shutdown)?;
        if let Err(source) = outcome {
            // Another sync may have applied one since.
            let sync_failure = sync_failure.filter(|_| !snapshot_applied(&self.node));
            return Err(refused(
                asked,
                &self.rgs_url,
                sync_failure,
                payment_limit(&self.node.list_channels()),
                self.node.fail_stop(),
                source,
            ));
        }
        Ok(attempt)
    }
}

/// Writes the feed entry of a send the node accepted. LDK can settle or fail it first, so the
/// record is read and the entry written under the lock the event loop takes.
async fn record_handed_over(
    activity: &ActivityStore,
    node: &Node,
    payment_id: PaymentId,
    payment_hash: PaymentHash,
    amount: Msat,
) {
    if let Err(err) = activity::record_ln_send_handed_over_locked(
        activity,
        payment_id,
        Some(payment_hash),
        amount,
        activity::unix_now_secs(),
        || async {
            match node.payment_record_async(&payment_id).await {
                Ok(Some(record)) => Some(record),
                Ok(None) => {
                    log::warn!("no record of accepted send {payment_hash}");
                    None
                }
                Err(err) => {
                    log::warn!("reading the record of accepted send {payment_hash}: {err}");
                    None
                }
            }
        },
    )
    .await
    {
        log::warn!("recording ln_send {payment_hash} in activity feed: {err}");
    }
}

#[cfg(test)]
mod tests {
    use tender_core::scan::scan;
    use tender_ldk_engine::lightning_invoice::Bolt11Invoice;
    use tender_ldk_engine::payment::{PaymentDetails, PaymentKind};

    use super::*;

    const HASH: PaymentHash = PaymentHash([1; 32]);
    const OTHER: PaymentHash = PaymentHash([2; 32]);
    const THIRD: PaymentHash = PaymentHash([3; 32]);
    const TEXT: &str = "bitcoin:?lightning=a&lightning=b";

    /// The records of a text whose only invoice holds `record`.
    fn alone(record: Record) -> Records {
        Records {
            chosen: (HASH, record),
            others: Vec::new(),
        }
    }

    fn sent(payment_hash: PaymentHash, state: SendState) -> Record {
        Record::Sent(Payment {
            payment_hash,
            amount: Some(Msat(1)),
            state,
        })
    }

    /// A regtest invoice for `payment_hash`, issued at `issued` since the Unix epoch, expiring
    /// an hour later.
    fn invoice(payment_hash: PaymentHash, issued: Duration) -> Bolt11Invoice {
        use tender_ldk_engine::bitcoin::secp256k1::{Secp256k1, SecretKey};
        use tender_ldk_engine::lightning_invoice::InvoiceBuilder;
        use tender_ldk_engine::lightning_types::payment::PaymentSecret;

        let secp = Secp256k1::new();
        let key = SecretKey::from_slice(&[0x42; 32]).unwrap();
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
    }

    /// The text `bitcoin:?lightning=<HASH>&lightning=<OTHER>`, scanned once both expired.
    fn expired() -> ScanError {
        let issued = Duration::from_hours(500_000);
        let text = format!(
            "bitcoin:?lightning={}&lightning={}",
            invoice(HASH, issued),
            invoice(OTHER, issued)
        );
        scan(&text, Network::Regtest, issued + Duration::from_hours(2)).unwrap_err()
    }

    /// A send's record as this node writes it: a failure has its reason, here none.
    fn outbound(status: PaymentStatus, amount_msat: Option<u64>) -> PaymentRecord {
        let failure =
            (status == PaymentStatus::Failed).then_some(FailureProvenance::Recorded(None));
        PaymentRecord {
            details: outbound_details(status, amount_msat),
            failure,
        }
    }

    fn outbound_details(status: PaymentStatus, amount_msat: Option<u64>) -> PaymentDetails {
        PaymentDetails {
            id: PaymentId([1; 32]),
            kind: PaymentKind::Bolt11 {
                hash: HASH,
                preimage: None,
                secret: None,
                counterparty_skimmed_fee_msat: None,
            },
            amount_msat,
            fee_paid_msat: Some(1_000),
            direction: PaymentDirection::Outbound,
            status,
            latest_update_timestamp: 0,
        }
    }

    fn state(status: PaymentStatus) -> Option<SendState> {
        match record(HASH, Some(&outbound(status, Some(10_000_000)))) {
            Record::Sent(payment) => Some(payment.state),
            _ => None,
        }
    }

    #[test]
    fn a_send_is_read_with_its_state_and_fee() {
        assert_eq!(state(PaymentStatus::Pending), Some(SendState::Pending));
        assert_eq!(
            state(PaymentStatus::Failed),
            Some(SendState::Failed {
                reason: Some(Reason::from_ldk(None))
            })
        );
        assert_eq!(
            state(PaymentStatus::Succeeded),
            Some(SendState::Succeeded {
                fee: Some(Msat(1_000))
            })
        );
    }

    #[test]
    fn a_failed_send_has_the_reason_the_node_recorded_and_none_from_older_code() {
        let failed = |failure| {
            record(
                HASH,
                Some(&PaymentRecord {
                    details: outbound_details(PaymentStatus::Failed, Some(1)),
                    failure: Some(failure),
                }),
            )
        };
        let reason = |reason| {
            Record::Sent(Payment {
                payment_hash: HASH,
                amount: Some(Msat(1)),
                state: SendState::Failed { reason },
            })
        };
        let route = Some(PaymentFailureReason::RouteNotFound);
        assert_eq!(
            failed(FailureProvenance::Recorded(route)),
            reason(Some(Reason::from_ldk(route)))
        );
        assert_eq!(
            failed(FailureProvenance::Recorded(None)),
            reason(Some(Reason::from_ldk(None)))
        );
        assert_eq!(failed(FailureProvenance::Legacy), reason(None));
    }

    #[test]
    fn a_first_send_is_first_and_one_after_a_failure_is_again() {
        assert!(matches!(
            attempt(TEXT, &alone(Record::Nothing)),
            Ok(Attempt::First)
        ));
        let failed = record(HASH, Some(&outbound(PaymentStatus::Failed, Some(1))));
        assert!(matches!(attempt(TEXT, &alone(failed)), Ok(Attempt::Again)));
    }

    #[test]
    fn a_send_pending_or_succeeded_is_not_sent_again() {
        for status in [PaymentStatus::Pending, PaymentStatus::Succeeded] {
            let earlier = record(HASH, Some(&outbound(status, Some(1))));
            assert!(matches!(
                attempt(TEXT, &alone(earlier)),
                Err(PayError::Duplicate {
                    payment_hash: HASH,
                    ..
                })
            ));
        }
    }

    #[test]
    fn a_send_to_an_invoice_the_wallet_made_is_refused() {
        let mut received = outbound(PaymentStatus::Succeeded, Some(1));
        received.details.direction = PaymentDirection::Inbound;
        assert_eq!(record(HASH, Some(&received)), Record::Inbound);
        assert!(matches!(
            attempt(TEXT, &alone(Record::Inbound)),
            Err(PayError::OwnInvoice { payment_hash: HASH })
        ));
    }

    #[test]
    fn a_receive_hides_a_send_only_for_the_invoice_the_text_chooses() {
        let lookup = |has_inbound, outbound| PaymentHashLookup {
            has_inbound,
            outbound,
        };
        for (status, state) in [
            (PaymentStatus::Pending, SendState::Pending),
            (
                PaymentStatus::Succeeded,
                SendState::Succeeded {
                    fee: Some(Msat(1_000)),
                },
            ),
        ] {
            let both = lookup(true, Some(outbound(status, Some(1))));
            let others = [(OTHER, both.clone())];
            let decide = |chosen: &PaymentHashLookup| {
                attempt(TEXT, &Records::from_lookups((HASH, chosen), &others))
            };
            for chosen in [
                lookup(false, None),
                lookup(false, Some(outbound(PaymentStatus::Failed, Some(1)))),
            ] {
                assert!(
                    matches!(
                        decide(&chosen),
                        Err(PayError::SentToAnother { pays: HASH, sent: OTHER, state: held, .. })
                            if held == state
                    ),
                    "{status:?}"
                );
            }
            assert!(matches!(
                decide(&both),
                Err(PayError::OwnInvoice { payment_hash: HASH })
            ));
        }
        let received = [(OTHER, lookup(true, None))];
        let first = Records::from_lookups((HASH, &lookup(false, None)), &received);
        assert!(matches!(attempt(TEXT, &first), Ok(Attempt::First)));
    }

    #[test]
    fn a_text_is_answered_by_a_send_to_any_invoice_it_names() {
        let failed = SendState::Failed { reason: None };
        let pending = SendState::Pending;
        let succeeded = SendState::Succeeded { fee: None };
        let records = |chosen, others: &[(PaymentHash, Record)]| Records {
            chosen: (HASH, chosen),
            others: others.to_vec(),
        };
        let other_sent = |state| PayError::SentToAnother {
            input: TEXT.to_string(),
            pays: HASH,
            sent: OTHER,
            state,
        };
        let cases = [
            (
                records(Record::Inbound, &[(OTHER, sent(OTHER, pending))]),
                Err(PayError::OwnInvoice { payment_hash: HASH }),
            ),
            (
                records(sent(HASH, succeeded), &[(OTHER, sent(OTHER, pending))]),
                Err(PayError::Duplicate {
                    payment_hash: HASH,
                    state: succeeded,
                }),
            ),
            (
                records(sent(HASH, pending), &[(OTHER, Record::Nothing)]),
                Err(PayError::Duplicate {
                    payment_hash: HASH,
                    state: pending,
                }),
            ),
            (
                records(Record::Nothing, &[(OTHER, sent(OTHER, pending))]),
                Err(other_sent(pending)),
            ),
            (
                records(Record::Nothing, &[(OTHER, sent(OTHER, succeeded))]),
                Err(other_sent(succeeded)),
            ),
            (
                records(sent(HASH, failed), &[(OTHER, sent(OTHER, succeeded))]),
                Err(other_sent(succeeded)),
            ),
            (
                records(
                    Record::Nothing,
                    &[(THIRD, Record::Nothing), (OTHER, sent(OTHER, pending))],
                ),
                Err(other_sent(pending)),
            ),
            (
                records(
                    Record::Nothing,
                    &[(OTHER, Record::Inbound), (THIRD, sent(THIRD, failed))],
                ),
                Ok(Attempt::First),
            ),
            (
                records(sent(HASH, failed), &[(OTHER, Record::Nothing)]),
                Ok(Attempt::Again),
            ),
        ];
        for (records, expected) in cases {
            let decided = attempt(TEXT, &records);
            assert_eq!(
                format!("{decided:?}"),
                format!("{expected:?}"),
                "{records:?}"
            );
        }
    }

    #[test]
    fn only_an_invoice_of_the_wallets_network_passes_and_any_other_is_refused_naming_both() {
        let currencies = [
            Currency::Bitcoin,
            Currency::BitcoinTestnet,
            Currency::Regtest,
            Currency::Signet,
            Currency::Simnet,
        ];
        for (network, own) in [
            (Network::Regtest, Currency::Regtest),
            (Network::Signet, Currency::Signet),
        ] {
            for invoice_currency in currencies.clone() {
                let checked = on_network(HASH, network, invoice_currency.clone());
                if invoice_currency == own {
                    assert!(checked.is_ok(), "{network} {invoice_currency}");
                } else {
                    let expected = InvoiceCurrency::from(invoice_currency.clone());
                    assert!(
                        matches!(
                            checked,
                            Err(PayError::OtherNetwork { payment_hash, currency, network: refused })
                                if payment_hash == HASH
                                    && currency == expected
                                    && refused == network
                        ),
                        "{network} {invoice_currency}"
                    );
                }
            }
        }
        assert!(matches!(
            on_network(HASH, Network::Regtest, Currency::Simnet),
            Err(PayError::OtherNetwork {
                currency: InvoiceCurrency::Simnet,
                network: Network::Regtest,
                ..
            })
        ));
    }

    #[test]
    fn a_reason_reads_back_from_its_name_and_converts_to_send_failure() {
        for failure in [
            SendFailure::BlindedPathCreationFailed,
            SendFailure::InvoiceRequestExpired,
            SendFailure::InvoiceRequestRejected,
            SendFailure::PaymentExpired,
            SendFailure::RecipientRejected,
            SendFailure::RetriesExhausted,
            SendFailure::RouteNotFound,
            SendFailure::UnexpectedError,
            SendFailure::Unknown,
            SendFailure::UnknownRequiredFeatures,
            SendFailure::UserAbandoned,
        ] {
            let reason = Reason::from(failure);
            assert_eq!(reason.as_send_failure(), failure);
            assert_eq!(SendFailure::from(reason), failure);
            assert_eq!(reason.code(), failure.code());
            assert_eq!(reason.code().parse(), Ok(reason), "{}", reason.code());
        }
        assert_eq!(Reason::from_ldk(None), Reason::from(SendFailure::Unknown));
        assert_eq!(
            Reason::from_ldk(Some(PaymentFailureReason::RouteNotFound)),
            Reason::from(SendFailure::RouteNotFound)
        );
        assert_eq!(
            "no_such_reason".parse::<Reason>(),
            Err(NotReason("no_such_reason".to_string()))
        );
    }

    #[test]
    #[expect(clippy::too_many_lines, reason = "one case per error variant")]
    fn each_pay_error_reports_its_kind() {
        let max_fee = MaxRoutingFee(Msat(1_000));
        let cases = [
            (
                PayError::AmountGiven {
                    payment_hash: HASH,
                    invoice: Msat(10),
                    given: Msat(20),
                },
                ErrorKind::Rule,
            ),
            (
                PayError::AmountMissing { payment_hash: HASH },
                ErrorKind::Rule,
            ),
            (
                PayError::AmountOverLimit {
                    payment_hash: HASH,
                    amount: Msat(20),
                    limit: Msat(10),
                },
                ErrorKind::Rule,
            ),
            (PayError::AmountZero { payment_hash: HASH }, ErrorKind::Rule),
            (
                PayError::Duplicate {
                    payment_hash: HASH,
                    state: SendState::Pending,
                },
                ErrorKind::State,
            ),
            (
                PayError::DuplicateRaced {
                    payment_hash: HASH,
                    max_fee,
                    source: NodeError::DuplicatePayment,
                },
                ErrorKind::State,
            ),
            (PayError::Expired { payment_hash: HASH }, ErrorKind::Rule),
            (
                PayError::FailStopped {
                    payment_hash: HASH,
                    stop: Box::new(fail_stop()),
                },
                ErrorKind::Transient,
            ),
            (PayError::NoChannel { payment_hash: HASH }, ErrorKind::State),
            (
                PayError::NotRunning {
                    payment_hash: HASH,
                    source: NodeError::NotRunning,
                },
                ErrorKind::Transient,
            ),
            (PayError::OwnInvoice { payment_hash: HASH }, ErrorKind::Rule),
            (
                PayError::Payment {
                    payment_hash: HASH,
                    source: NodeError::PersistenceFailed,
                },
                ErrorKind::Internal,
            ),
            (
                PayError::ReadShutdown {
                    payment_hash: HASH,
                    source: crate::cancelled(),
                },
                ErrorKind::Transient,
            ),
            (
                PayError::RecordFailed {
                    payment_hash: HASH,
                    max_fee,
                    source: NodeError::PersistenceFailed,
                },
                ErrorKind::Internal,
            ),
            (
                PayError::Send {
                    payment_hash: HASH,
                    max_fee,
                    source: NodeError::PaymentSendingFailed,
                },
                ErrorKind::Rule,
            ),
            (
                PayError::SendOverLimit {
                    payment_hash: HASH,
                    amount: Msat(10),
                    max_fee,
                    limit: Msat(10),
                    source: NodeError::RouteNotFound,
                },
                ErrorKind::Rule,
            ),
            (
                PayError::SentToAnother {
                    input: TEXT.to_string(),
                    pays: HASH,
                    sent: OTHER,
                    state: SendState::Pending,
                },
                ErrorKind::State,
            ),
            (
                PayError::Shutdown {
                    payment_hash: HASH,
                    source: crate::cancelled(),
                },
                ErrorKind::Transient,
            ),
            (
                PayError::Unusable {
                    payment_hash: HASH,
                    waited: Duration::from_secs(30),
                },
                ErrorKind::Transient,
            ),
        ];
        for (error, expected) in cases {
            assert_eq!(error.kind(), expected, "{error}");
        }
    }

    fn rgs_url() -> RgsUrl {
        "http://127.0.0.1:1".parse().unwrap()
    }

    /// A send of 1,000 msat with at most 1 msat of fees.
    const ASKED: Asked = Asked {
        payment_hash: HASH,
        amount: Msat(1_000),
        max_fee: MaxRoutingFee(Msat(1)),
    };

    fn fail_stop() -> FailStop {
        FailStop {
            operation: tender_ldk_engine::FailStopOperation::ReserveWrite,
            record: tender_ldk_engine::FailStopRecord::Payment(PaymentId(HASH.0)),
            cause: tender_ldk_engine::FailStopCause::Cancelled,
        }
    }

    /// [`within_limit`]'s answer to a send of `amount` msat with `max_fee` msat of fees, with how
    /// many times it read the records.
    fn checked(
        amount: u64,
        max_fee: u64,
        limit: Option<u64>,
        records: Result<Records, PayError>,
    ) -> (Result<(), PayError>, usize) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let mut record_reads = 0_usize;
        let asked = Asked {
            payment_hash: HASH,
            amount: Msat(amount),
            max_fee: MaxRoutingFee(Msat(max_fee)),
        };
        let checked = runtime.block_on(within_limit(TEXT, asked, limit.map(Msat), || {
            record_reads += 1;
            async { records }
        }));
        (checked, record_reads)
    }

    #[test]
    fn only_a_send_whose_amount_alone_is_over_the_limit_is_refused_before_the_node_is_asked() {
        for unsent in [
            Record::Nothing,
            sent(HASH, SendState::Failed { reason: None }),
        ] {
            assert!(matches!(
                checked(1_001, 0, Some(1_000), Ok(alone(unsent))),
                (
                    Err(PayError::AmountOverLimit {
                        payment_hash: HASH,
                        amount: Msat(1_001),
                        limit: Msat(1_000),
                    }),
                    1
                )
            ));
        }
        for (amount, max_fee, limit) in [
            (1_000, 0, Some(1_000)),
            (1_000, 50, Some(1_000)),
            (1_001, 0, None),
        ] {
            assert!(matches!(
                checked(amount, max_fee, limit, Ok(alone(Record::Nothing))),
                (Ok(()), 0)
            ));
        }
    }

    #[test]
    fn a_send_over_the_limit_whose_records_cannot_be_read_again_is_answered_with_why() {
        let unread = PayError::Payment {
            payment_hash: HASH,
            source: NodeError::PersistenceFailed,
        };
        assert!(matches!(
            checked(1_001, 0, Some(1_000), Err(unread)),
            (
                Err(PayError::Payment {
                    payment_hash: HASH,
                    source: NodeError::PersistenceFailed,
                }),
                1
            )
        ));
    }

    #[test]
    fn a_send_over_the_limit_that_repeats_one_is_answered_with_that_send() {
        for state in [SendState::Pending, SendState::Succeeded { fee: None }] {
            assert!(matches!(
                checked(1_001, 0, Some(1_000), Ok(alone(sent(HASH, state)))).0,
                Err(PayError::Duplicate { payment_hash: HASH, state: found }) if found == state
            ));
            let other = Records {
                chosen: (HASH, Record::Nothing),
                others: vec![(OTHER, sent(OTHER, state))],
            };
            assert!(matches!(
                checked(1_001, 0, Some(1_000), Ok(other)).0,
                Err(PayError::SentToAnother {
                    pays: HASH,
                    sent: OTHER,
                    ..
                })
            ));
        }
    }

    #[test]
    fn a_fail_stopped_send_carries_the_nodes_cause_and_waits_for_a_restart() {
        let error = refused(
            ASKED,
            &rgs_url(),
            None,
            None,
            Some(fail_stop()),
            NodeError::FailStopped,
        );
        assert!(
            matches!(
                &error,
                PayError::FailStopped { payment_hash: HASH, stop } if **stop == fail_stop()
            ),
            "{error:?}"
        );
        assert_eq!(error.kind(), ErrorKind::Transient);
    }

    #[test]
    fn a_fail_stopped_refusal_with_no_cause_read_stays_the_nodes_refusal() {
        let error = refused(ASKED, &rgs_url(), None, None, None, NodeError::FailStopped);
        assert!(
            matches!(
                &error,
                PayError::Send {
                    source: NodeError::FailStopped,
                    ..
                }
            ),
            "{error:?}"
        );
    }

    #[test]
    fn a_store_failure_at_a_send_is_record_failed_with_or_without_a_fail_stop() {
        let send = |fail_stop| {
            refused(
                ASKED,
                &rgs_url(),
                Some(NodeError::GossipUpdateTimeout),
                None,
                fail_stop,
                NodeError::PersistenceFailed,
            )
        };
        for error in [send(None), send(Some(fail_stop()))] {
            assert!(
                matches!(
                    &error,
                    PayError::RecordFailed {
                        payment_hash: HASH,
                        source: NodeError::PersistenceFailed,
                        ..
                    }
                ),
                "{error:?}"
            );
            assert_eq!(error.kind(), ErrorKind::Internal);
        }
    }

    #[test]
    fn no_route_after_a_failed_first_snapshot_names_the_rgs_server() {
        let error = refused(
            ASKED,
            &rgs_url(),
            Some(NodeError::GossipUpdateTimeout),
            None,
            None,
            NodeError::RouteNotFound,
        );
        assert!(
            matches!(
                &error,
                PayError::NoSnapshot {
                    rgs_url,
                    source: NodeError::GossipUpdateTimeout,
                    ..
                } if rgs_url.to_string() == "http://127.0.0.1:1"
            ),
            "{error:?}"
        );
        // The server may answer the next sync.
        assert_eq!(error.kind(), ErrorKind::Transient);
    }

    #[test]
    fn a_send_refused_with_a_snapshot_or_with_a_route_names_no_rgs_server() {
        let send =
            |sync_failure, source| refused(ASKED, &rgs_url(), sync_failure, None, None, source);
        assert!(matches!(
            send(None, NodeError::RouteNotFound),
            PayError::Send { .. }
        ));
        assert!(matches!(
            send(
                Some(NodeError::GossipUpdateTimeout),
                NodeError::PaymentSendingFailed
            ),
            PayError::Send { .. }
        ));
        assert!(matches!(
            send(
                Some(NodeError::GossipUpdateTimeout),
                NodeError::DuplicatePayment
            ),
            PayError::DuplicateRaced { .. }
        ));
        assert!(matches!(
            send(Some(NodeError::GossipUpdateTimeout), NodeError::NotRunning),
            PayError::NotRunning { .. }
        ));
    }

    #[test]
    fn no_route_names_both_limits_only_for_a_send_they_take_over_what_one_payment_can_carry() {
        let send = |sync_failure, limit: u64, source| {
            refused(
                ASKED,
                &rgs_url(),
                sync_failure,
                Some(Msat(limit)),
                None,
                source,
            )
        };
        for limit in [1_000, 999] {
            let error = send(None, limit, NodeError::RouteNotFound);
            assert!(
                matches!(
                    error,
                    PayError::SendOverLimit {
                        payment_hash: HASH,
                        amount: Msat(1_000),
                        max_fee: MaxRoutingFee(Msat(1)),
                        limit: Msat(named),
                        source: NodeError::RouteNotFound,
                    } if named == limit
                ),
                "{error:?}"
            );
        }
        assert!(matches!(
            send(None, 1_001, NodeError::RouteNotFound),
            PayError::Send { .. }
        ));
        assert!(matches!(
            send(None, 1_000, NodeError::PaymentSendingFailed),
            PayError::Send { .. }
        ));
        assert!(matches!(
            send(
                Some(NodeError::GossipUpdateTimeout),
                1_000,
                NodeError::RouteNotFound
            ),
            PayError::NoSnapshot { .. }
        ));
    }

    /// [`send_all_plan`]'s answer, with whether it read the balance.
    fn sized_all(
        invoiced: Option<u64>,
        records: Records,
        limit: Option<u64>,
    ) -> (Result<SendAllPlan, Bolt11SendAllError>, bool) {
        let read = std::cell::Cell::new(false);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let planned = runtime.block_on(send_all_plan(
            TEXT,
            HASH,
            invoiced.map(Msat),
            None,
            || async { Ok(records) },
            || {
                read.set(true);
                limit.map(Msat)
            },
        ));
        (planned, read.get())
    }

    #[test]
    fn a_repeated_send_of_everything_is_answered_before_the_balance_is_read() {
        let records = |chosen| Records {
            chosen: (HASH, chosen),
            others: Vec::new(),
        };
        let pending = records(sent(HASH, SendState::Pending));
        // The first send emptied the balance.
        let (refused, read) = sized_all(None, pending, Some(0));
        assert!(
            matches!(
                refused,
                Err(Bolt11SendAllError::Refused(PayError::Duplicate { .. }))
            ),
            "{refused:?}"
        );
        assert!(!read);
    }

    #[test]
    fn a_send_of_everything_takes_an_amountless_invoice_and_a_usable_channel() {
        let fresh = || Records {
            chosen: (HASH, Record::Nothing),
            others: Vec::new(),
        };
        assert!(matches!(
            sized_all(Some(5), fresh(), Some(1_000_000)).0,
            Err(Bolt11SendAllError::AmountGiven {
                invoice: Msat(5),
                ..
            })
        ));
        assert!(matches!(
            sized_all(None, fresh(), None).0,
            Err(Bolt11SendAllError::NoUsableChannel { .. })
        ));
        assert!(matches!(
            sized_all(None, fresh(), Some(50_000)).0,
            Err(Bolt11SendAllError::SendAll {
                source: SendAllError::InsufficientForFee { .. },
                ..
            })
        ));
        let plan = sized_all(None, fresh(), Some(1_060_000)).0.unwrap();
        assert_eq!(plan.amount, Msat(1_000_000));
    }

    #[test]
    fn parse_invoice_scans_on_the_blocking_pool_for_the_wallets_network_and_clock() {
        use tender_core::scan::Found;
        use tender_ldk_engine::bitcoin::secp256k1::{Secp256k1, SecretKey};
        use tender_ldk_engine::lightning_invoice::InvoiceBuilder;
        use tender_ldk_engine::lightning_types::payment::PaymentSecret;

        let issued = Duration::from_hours(500_000);
        let secp = Secp256k1::new();
        let key = SecretKey::from_slice(&[0x42; 32]).unwrap();
        let expected = InvoiceBuilder::new(Currency::Regtest)
            .description("coffee".to_string())
            .payment_hash(HASH)
            .payment_secret(PaymentSecret([8; 32]))
            .duration_since_epoch(issued)
            .min_final_cltv_expiry_delta(144)
            .build_signed(|digest| secp.sign_ecdsa_recoverable(digest, &key))
            .unwrap();
        let text = format!("  LIGHTNING:{}\n", expected.to_string().to_uppercase());
        let at = move || Ok(issued + Duration::from_secs(60));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let parsed = parse_invoice_on(runtime.handle(), Network::Regtest, text.clone(), at)
                .await
                .unwrap();
            assert_eq!(parsed.invoice(), &expected);
            assert_eq!(parsed.input(), text.trim());

            let refused = parse_invoice_on(runtime.handle(), Network::Signet, text.clone(), at)
                .await
                .unwrap_err();
            assert!(
                matches!(
                    refused,
                    ParseInvoiceError::Scan(ScanError::WrongNetwork {
                        ref input,
                        network: Network::Signet,
                        found: Found::Bolt11(InvoiceCurrency::Regtest),
                    }) if *input == text.trim()
                ),
                "{refused:?}"
            );
            assert_eq!(refused.kind(), ErrorKind::Rule);

            let before_epoch = UNIX_EPOCH
                .duration_since(UNIX_EPOCH + Duration::from_secs(1))
                .unwrap_err();
            let clock = parse_invoice_on(runtime.handle(), Network::Regtest, text.clone(), move || {
                Err(before_epoch)
            })
            .await
            .unwrap_err();
            assert!(matches!(clock, ParseInvoiceError::Clock(_)), "{clock:?}");
            assert_eq!(clock.kind(), ErrorKind::Internal);

            let dest_bolt11 =
                parse_destination_on(runtime.handle(), Network::Regtest, text, at)
                    .await
                    .unwrap();
            assert!(
                matches!(dest_bolt11, Destination::Bolt11(payable) if payable.invoice() == &expected)
            );
            let dest_lnurl = parse_destination_on(
                runtime.handle(),
                Network::Regtest,
                "  alice@example.com  ".to_string(),
                at,
            )
            .await
            .unwrap();
            assert!(
                matches!(dest_lnurl, Destination::Lnurl(target) if target.to_string() == "alice@example.com")
            );
            let dest_onchain = parse_destination_on(
                runtime.handle(),
                Network::Regtest,
                "bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080".to_string(),
                at,
            )
            .await
            .unwrap();
            assert!(matches!(dest_onchain, Destination::OnChain(_)));
        });
        assert_eq!(
            ParseInvoiceError::Shutdown(crate::cancelled()).kind(),
            ErrorKind::Transient
        );
    }

    fn check_expired_destination(
        raw: String,
        issued: Duration,
        answer: Result<Records, PayError>,
    ) -> (
        Result<Destination, ParseInvoiceError>,
        Option<Vec<PaymentHash>>,
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let after_expiry = move || Ok(issued + Duration::from_hours(2));
        runtime.block_on(async {
            let mut seen = None;
            let parsed =
                parse_destination_on(runtime.handle(), Network::Regtest, raw, after_expiry).await;
            let out = check_expired_with(parsed, async |retry_set| {
                seen = Some(retry_set.hashes().collect());
                answer
            })
            .await;
            (out, seen)
        })
    }

    #[test]
    fn parse_destination_reports_duplicate_and_sent_to_another_on_expired_bolt11() {
        let issued = Duration::from_hours(500_000);
        let text = format!(
            "bitcoin:?lightning={}&lightning={}",
            invoice(HASH, issued),
            invoice(OTHER, issued)
        );
        for state in [SendState::Pending, SendState::Succeeded { fee: None }] {
            let (err, seen) = check_expired_destination(
                text.clone(),
                issued,
                Ok(Records {
                    chosen: (HASH, sent(HASH, state)),
                    others: vec![(OTHER, Record::Nothing)],
                }),
            );
            assert_eq!(seen.as_deref(), Some(&[HASH, OTHER][..]));
            let duplicate = err.unwrap_err();
            assert!(
                matches!(
                    duplicate,
                    ParseInvoiceError::Duplicate {
                        payment_hash: HASH,
                        state: found,
                        ref expired,
                    } if found == state
                        && matches!(**expired, ScanError::Expired { ref input, .. } if *input == text)
                ),
                "{state}: {duplicate:?}"
            );
            assert_eq!(duplicate.kind(), ErrorKind::State);

            let (err, _) = check_expired_destination(
                text.clone(),
                issued,
                Ok(Records {
                    chosen: (HASH, Record::Nothing),
                    others: vec![(OTHER, sent(OTHER, state))],
                }),
            );
            let sent_other = err.unwrap_err();
            assert!(
                matches!(
                    sent_other,
                    ParseInvoiceError::SentToAnother {
                        pays: HASH,
                        sent: OTHER,
                        state: found,
                        ref expired,
                    } if found == state
                        && matches!(**expired, ScanError::Expired { ref input, .. } if *input == text)
                ),
                "{state}: {sent_other:?}"
            );
            assert_eq!(sent_other.kind(), ErrorKind::State);
        }
    }

    #[test]
    fn parse_destination_reports_unchecked_and_skips_records_for_non_expired() {
        let issued = Duration::from_hours(500_000);
        let text = format!(
            "bitcoin:?lightning={}&lightning={}",
            invoice(HASH, issued),
            invoice(OTHER, issued)
        );
        let (err, _) = check_expired_destination(
            text.clone(),
            issued,
            Err(PayError::Payment {
                payment_hash: HASH,
                source: NodeError::PersistenceFailed,
            }),
        );
        let unchecked = err.unwrap_err();
        assert!(
            matches!(
                unchecked,
                ParseInvoiceError::Unchecked {
                    expired: ScanError::Expired { ref input, .. },
                    ref source,
                } if *input == text
                    && matches!(
                        **source,
                        PayError::Payment {
                            payment_hash: HASH,
                            source: NodeError::PersistenceFailed,
                        }
                    )
            ),
            "{unchecked:?}"
        );
        assert_eq!(unchecked.kind(), ErrorKind::Internal);

        let (err, _) = check_expired_destination(
            text.clone(),
            issued,
            Ok(Records {
                chosen: (HASH, Record::Nothing),
                others: vec![(OTHER, Record::Nothing)],
            }),
        );
        assert!(matches!(
            err.unwrap_err(),
            ParseInvoiceError::Scan(ScanError::Expired { ref input, .. }) if *input == text
        ));

        let (ok, seen) = check_expired_destination(
            "bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080".to_string(),
            issued,
            Err(PayError::Payment {
                payment_hash: HASH,
                source: NodeError::PersistenceFailed,
            }),
        );
        assert_eq!(seen, None);
        assert!(matches!(ok.unwrap(), Destination::OnChain(_)));
    }

    #[test]
    fn an_expired_text_answers_a_send_to_any_invoice_it_names() {
        let text = match expired() {
            ScanError::Expired { input, .. } => input,
            other => panic!("{other:?}"),
        };
        let records = |chosen, other| Records {
            chosen: (HASH, chosen),
            others: vec![(OTHER, other)],
        };
        for state in [SendState::Pending, SendState::Succeeded { fee: None }] {
            let answered = expired_or_sent(
                &text,
                &records(sent(HASH, state), Record::Nothing),
                expired(),
            );
            assert!(
                matches!(
                    answered,
                    ParseInvoiceError::Duplicate {
                        payment_hash: HASH,
                        state: found,
                        ref expired,
                    } if found == state
                        && matches!(
                            **expired,
                            ScanError::Expired { ref input, .. } if *input == text
                        )
                ),
                "{state}: {answered:?}"
            );
            let answered = expired_or_sent(
                &text,
                &records(Record::Nothing, sent(OTHER, state)),
                expired(),
            );
            assert!(
                matches!(
                    answered,
                    ParseInvoiceError::SentToAnother {
                        pays: HASH,
                        sent: OTHER,
                        state: found,
                        ref expired,
                    } if found == state
                        && matches!(
                            **expired,
                            ScanError::Expired { ref input, .. } if *input == text
                        )
                ),
                "{state}: {answered:?}"
            );
            assert_eq!(answered.kind(), ErrorKind::State);
        }
        for (chosen, other) in [
            (
                sent(HASH, SendState::Failed { reason: None }),
                Record::Inbound,
            ),
            (Record::Inbound, Record::Nothing),
            (
                Record::Nothing,
                sent(OTHER, SendState::Failed { reason: None }),
            ),
        ] {
            let answered = expired_or_sent(&text, &records(chosen, other), expired());
            assert!(
                matches!(
                    answered,
                    ParseInvoiceError::Scan(ScanError::Expired { ref input, ref retry_set, .. })
                        if *input == text
                            && retry_set.hashes().collect::<Vec<_>>() == [HASH, OTHER]
                ),
                "{chosen:?} {other:?}: {answered:?}"
            );
        }
    }

    /// [`after_waits`]'s answer, with how many times it checked expiry and read the records.
    fn decided(
        waits: Waits,
        initial: Attempt,
        expired: bool,
        records: Records,
    ) -> (String, usize, usize) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let (mut expiry_checks, mut record_reads) = (0_usize, 0_usize);
        let decided = runtime.block_on(after_waits(
            TEXT,
            HASH,
            waits,
            initial,
            || {
                expiry_checks += 1;
                expired
            },
            || {
                record_reads += 1;
                async { Ok(records) }
            },
        ));
        (format!("{decided:?}"), expiry_checks, record_reads)
    }

    #[test]
    fn a_send_made_during_a_wait_wins_over_how_the_wait_ended() {
        let failed = SendState::Failed { reason: None };
        let pending = SendState::Pending;
        let succeeded = SendState::Succeeded { fee: None };
        let waited = Duration::from_secs(30);
        let refused = |error: PayError| format!("{:?}", Err::<Attempt, _>(error));
        let other = |state| {
            (
                Records {
                    chosen: (HASH, Record::Nothing),
                    others: vec![(OTHER, sent(OTHER, state))],
                },
                refused(PayError::SentToAnother {
                    input: TEXT.to_string(),
                    pays: HASH,
                    sent: OTHER,
                    state,
                }),
                0,
            )
        };
        let refusals = [
            (
                Waits::Waited(AfterWait::None),
                PayError::NoChannel { payment_hash: HASH },
                0,
            ),
            (
                Waits::Waited(AfterWait::Unusable { waited }),
                PayError::Unusable {
                    payment_hash: HASH,
                    waited,
                },
                0,
            ),
            (
                Waits::Waited(AfterWait::Usable),
                PayError::Expired { payment_hash: HASH },
                1,
            ),
        ];
        for (waits, refusal, expiry_checks) in refusals {
            let refusal = refused(refusal);
            let cases = [
                (
                    alone(sent(HASH, pending)),
                    refused(PayError::Duplicate {
                        payment_hash: HASH,
                        state: pending,
                    }),
                    0,
                ),
                (
                    alone(sent(HASH, succeeded)),
                    refused(PayError::Duplicate {
                        payment_hash: HASH,
                        state: succeeded,
                    }),
                    0,
                ),
                other(pending),
                other(succeeded),
                (
                    alone(Record::Inbound),
                    refused(PayError::OwnInvoice { payment_hash: HASH }),
                    0,
                ),
                (alone(Record::Nothing), refusal.clone(), expiry_checks),
                (alone(sent(HASH, failed)), refusal.clone(), expiry_checks),
            ];
            for (records, expected, checks) in cases {
                assert_eq!(
                    decided(waits, Attempt::First, true, records.clone()),
                    (expected, checks, 1),
                    "{waits:?} {records:?}"
                );
            }
        }
    }

    #[test]
    fn after_a_wait_that_ends_usable_and_unexpired_the_records_decide() {
        let usable = Waits::Waited(AfterWait::Usable);
        assert_eq!(
            decided(usable, Attempt::Again, false, alone(Record::Nothing)),
            ("Ok(First)".to_string(), 1, 1)
        );
        let failed = alone(sent(HASH, SendState::Failed { reason: None }));
        assert_eq!(
            decided(usable, Attempt::First, false, failed),
            ("Ok(Again)".to_string(), 1, 1)
        );
    }

    #[test]
    fn with_no_wait_neither_expiry_nor_records_are_checked_again() {
        let pending = alone(sent(HASH, SendState::Pending));
        assert_eq!(
            decided(Waits::NoWait, Attempt::Again, true, pending),
            ("Ok(Again)".to_string(), 0, 0)
        );
    }

    fn asked() -> Asked {
        Asked {
            payment_hash: HASH,
            amount: Msat(1_000),
            max_fee: MaxRoutingFee(Msat(10)),
        }
    }

    #[test]
    fn a_preflight_with_no_amount_answers_the_limit_alone() {
        for limit in [None, Some(Msat(5))] {
            assert_eq!(
                preflight_detail(HASH, None, limit).unwrap(),
                PreflightDetail::Amountless { limit }
            );
        }
    }

    #[test]
    fn a_preflight_says_how_the_amount_fits_the_limit() {
        let max_fee = MaxRoutingFee(Msat(10));
        let detail = |limit: Option<u64>| {
            preflight_detail(HASH, Some((Msat(1_000), max_fee)), limit.map(Msat))
        };
        let sized = |headroom| PreflightDetail::Sized {
            amount: Msat(1_000),
            headroom,
            max_fee,
        };
        assert_eq!(detail(None).unwrap(), sized(None));
        for (limit, fit) in [
            (1_010, PreflightFit::Fits),
            (1_009, PreflightFit::OverWithFee),
            (1_000, PreflightFit::OverWithFee),
        ] {
            let headroom = PreflightHeadroom {
                fit,
                limit: Msat(limit),
            };
            assert_eq!(detail(Some(limit)).unwrap(), sized(Some(headroom)));
        }
        assert!(matches!(
            detail(Some(999)),
            Err(PayError::AmountOverLimit {
                payment_hash: HASH,
                amount: Msat(1_000),
                limit: Msat(999),
            })
        ));
    }

    #[test]
    fn a_dry_runs_route_is_an_estimate_with_or_without_a_snapshot() {
        for had_snapshot in [false, true] {
            assert_eq!(
                classify_fee_estimate(asked(), Ok(7), had_snapshot, None, None).unwrap(),
                RoutingFeeEstimate::Estimated {
                    fee: Msat(7),
                    max_fee: asked().max_fee,
                }
            );
        }
    }

    #[test]
    fn a_dry_run_with_no_route_says_whether_it_had_a_snapshot() {
        let classify = |had_snapshot, limit_after| {
            classify_fee_estimate(
                asked(),
                Err(NodeError::RouteNotFound),
                had_snapshot,
                limit_after,
                None,
            )
            .unwrap()
        };
        let max_fee = asked().max_fee;
        assert_eq!(
            classify(false, Some(Msat(5))),
            RoutingFeeEstimate::NoSnapshot { max_fee }
        );
        for limit in [None, Some(Msat(5))] {
            assert_eq!(
                classify(true, limit),
                RoutingFeeEstimate::RouteNotFound { limit, max_fee }
            );
        }
    }

    #[test]
    fn a_dry_run_refused_by_a_stopped_node_names_a_fail_stop_if_it_had_one() {
        let classify = |source, stop| classify_fee_estimate(asked(), Err(source), true, None, stop);
        for source in [NodeError::FailStopped, NodeError::NotRunning] {
            assert!(matches!(
                classify(source, Some(fail_stop())),
                Err(RoutingFeeError::FailStopped { payment_hash: HASH, stop })
                    if *stop == fail_stop()
            ));
        }
        assert!(matches!(
            classify(NodeError::NotRunning, None),
            Err(RoutingFeeError::NotRunning {
                payment_hash: HASH,
                source: NodeError::NotRunning,
            })
        ));
    }

    #[test]
    fn any_other_refusal_of_a_dry_run_keeps_its_cause() {
        for source in [NodeError::InvalidInvoice, NodeError::FailStopped] {
            let answer = classify_fee_estimate(asked(), Err(source), true, None, None);
            assert!(matches!(
                answer,
                Err(RoutingFeeError::Unexpected {
                    amount: Msat(1_000),
                    max_fee: MaxRoutingFee(Msat(10)),
                    payment_hash: HASH,
                    source: kept,
                }) if kept == source
            ));
        }
    }

    #[test]
    fn an_estimate_refuses_an_amount_as_a_send_does() {
        let refused = |error| estimate_amount_refused(HASH, error);
        assert!(matches!(
            refused(AmountError::Given {
                invoice: Msat(1),
                given: Msat(2),
            }),
            RoutingFeeError::AmountGiven {
                payment_hash: HASH,
                invoice: Msat(1),
                given: Msat(2),
            }
        ));
        assert!(matches!(
            refused(AmountError::Missing),
            RoutingFeeError::AmountMissing { payment_hash: HASH }
        ));
        assert!(matches!(
            refused(AmountError::Zero),
            RoutingFeeError::AmountZero { payment_hash: HASH }
        ));
    }

    #[test]
    fn each_routing_fee_error_reports_its_kind() {
        let payment_hash = HASH;
        let rule = [
            RoutingFeeError::AmountGiven {
                payment_hash,
                invoice: Msat(1),
                given: Msat(2),
            },
            RoutingFeeError::AmountMissing { payment_hash },
            RoutingFeeError::AmountZero { payment_hash },
            RoutingFeeError::OtherNetwork {
                payment_hash,
                currency: InvoiceCurrency::from(Currency::Signet),
                network: Network::Regtest,
            },
        ];
        for error in rule {
            assert_eq!(error.kind(), ErrorKind::Rule, "{error}");
        }
        let transient = [
            RoutingFeeError::FailStopped {
                payment_hash,
                stop: Box::new(fail_stop()),
            },
            RoutingFeeError::NotRunning {
                payment_hash,
                source: NodeError::NotRunning,
            },
            RoutingFeeError::Shutdown {
                payment_hash,
                source: crate::cancelled(),
            },
        ];
        for error in transient {
            assert_eq!(error.kind(), ErrorKind::Transient, "{error}");
        }
        let unexpected = RoutingFeeError::Unexpected {
            amount: Msat(1),
            max_fee: MaxRoutingFee(Msat(1)),
            payment_hash,
            source: NodeError::InvalidInvoice,
        };
        assert_eq!(unexpected.kind(), ErrorKind::Internal);
    }

    #[test]
    fn a_route_is_held_to_the_fee_limit_and_otherwise_ldks_defaults() {
        let config = route_parameters_config(MaxRoutingFee(Msat(10)));
        let default = RouteParametersConfig::default();
        assert_eq!(config.max_total_routing_fee_msat, Some(10));
        assert_eq!(
            (
                config.max_total_cltv_expiry_delta,
                config.max_path_count,
                config.max_channel_saturation_power_of_half,
            ),
            (
                default.max_total_cltv_expiry_delta,
                default.max_path_count,
                default.max_channel_saturation_power_of_half,
            )
        );
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "boots a real Node on max_blocking_threads(1) to exercise concurrent handover and rollback"
    )]
    fn concurrent_record_handed_over_and_rollback_do_not_deadlock_on_single_blocking_thread() {
        use tender_core::activity::{ActivityId, ActivityKind, LnSendActivityStatus};
        use tender_ldk_engine::EventSink;
        use tender_ldk_engine::bitcoin::secp256k1::{PublicKey, Secp256k1, SecretKey};
        use tender_ldk_engine::lightning::util::persist::PaginatedKVStoreSyncWrapper;

        use crate::kv::{KvStore, Memory};
        use crate::wait::{EventChannels, NodeEventSink};

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let handle = runtime.handle().clone();

        let esplora = crate::tests::StubEsplora::start();
        let memory = Arc::new(Memory::default());
        let mut builder =
            tender_ldk_engine::Builder::from_config(tender_ldk_engine::config::Config {
                network: tender_ldk_engine::bitcoin::Network::Regtest,
                ..tender_ldk_engine::config::Config::default()
            });
        builder.set_log_facade_logger();
        builder.set_chain_source_esplora(esplora.url(), None);
        builder.set_runtime(handle.clone()).unwrap();
        let node = Arc::new(
            builder
                .build_with_store(
                    crate::Mnemonic::from_entropy(&[0x59; 16])
                        .unwrap()
                        .entropy(),
                    PaginatedKVStoreSyncWrapper(Arc::clone(&memory)),
                )
                .unwrap(),
        );
        let kv = KvStore::from_store(PaginatedKVStoreSyncWrapper(Arc::clone(&memory)));
        let activity = ActivityStore::new(kv.clone());
        let channels = EventChannels::new();
        let lsp = PublicKey::from_secret_key(
            &Secp256k1::new(),
            &SecretKey::from_slice(&[0x11; 32]).unwrap(),
        );
        let sink = NodeEventSink::new(
            Arc::downgrade(&node),
            kv,
            activity.clone(),
            lsp,
            Arc::clone(&channels.phase2_tx_slot),
            Arc::clone(&channels.subscriber_tx_slot),
            Arc::clone(&channels.end),
            Arc::clone(&channels.splice_watch_pending),
        );
        node.set_event_sink(Arc::clone(&sink) as Arc<dyn EventSink>)
            .unwrap();

        handle.block_on(async {
            let n = Arc::clone(&node);
            tokio::time::timeout(
                Duration::from_secs(5),
                handle.spawn_blocking(move || n.start()),
            )
            .await
            .expect("node.start must not deadlock")
            .unwrap()
            .unwrap();
        });

        let accepted_hash = PaymentHash([0xa1; 32]);
        let accepted_pid = PaymentId(accepted_hash.0);
        let rollback_hash = PaymentHash([0xa2; 32]);
        let rollback_invoice = invoice(rollback_hash, Duration::from_secs(2_000_000_000));

        // Occupy the sole blocking thread with a send whose rollback delivers PaymentFailed
        // synchronously while record_handed_over runs concurrently on the async worker.
        handle.block_on(async {
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let (proceed_tx, proceed_rx) = tokio::sync::oneshot::channel();
            let node_for_rollback = Arc::clone(&node);
            let handle_for_rollback = handle.clone();
            let rollback_task = handle.spawn_blocking(move || {
                let _ = entered_tx.send(());
                let _ = handle_for_rollback.block_on(proceed_rx);
                node_for_rollback
                    .bolt11_payment()
                    .send(&rollback_invoice, None)
            });

            entered_rx.await.unwrap();

            // First prove record_handed_over completes while the sole blocking thread is busy
            // (a spawn_blocking call under ln_send_lock would deadlock here).
            tokio::time::timeout(
                Duration::from_secs(5),
                record_handed_over(&activity, &node, accepted_pid, accepted_hash, Msat(5_000)),
            )
            .await
            .expect("record_handed_over must not wait on the blocking pool");

            // Now let the rollback run on the sole blocking thread while another
            // record_handed_over races concurrently for ln_send_lock.
            let accepted_hash_2 = PaymentHash([0xa3; 32]);
            let accepted_pid_2 = PaymentId(accepted_hash_2.0);
            let _ = proceed_tx.send(());
            let ((), rollback_res) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(
                    record_handed_over(
                        &activity,
                        &node,
                        accepted_pid_2,
                        accepted_hash_2,
                        Msat(6_000)
                    ),
                    rollback_task,
                )
            })
            .await
            .expect("concurrent record_handed_over and rollback must not deadlock");
            assert!(rollback_res.unwrap().is_err());

            let pending = activity
                .read_entry(ActivityId::LnSend(PaymentId(accepted_hash.0)))
                .await
                .unwrap()
                .expect("accepted send recorded");
            assert!(matches!(
                pending.kind,
                ActivityKind::LnSend {
                    status: LnSendActivityStatus::Pending,
                    ..
                }
            ));
            let failed = activity
                .read_entry(ActivityId::LnSend(PaymentId(rollback_hash.0)))
                .await
                .unwrap()
                .expect("rolled-back send recorded");
            assert!(matches!(
                failed.kind,
                ActivityKind::LnSend {
                    status: LnSendActivityStatus::Failed,
                    ..
                }
            ));
        });

        let _ = node.stop();
    }
}
