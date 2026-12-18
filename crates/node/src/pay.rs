//! Spec 00, Fee limits: a send whose routing fee is held to its limit. Spec 01,
//! Invoices and sends: a send returns once the node has it, is read back by its invoice, and
//! the wallet records why its latest attempt failed.

use std::fmt;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use ldk_node::lightning::events::PaymentFailureReason;
use ldk_node::lightning::ln::channelmanager::PaymentId;
use ldk_node::lightning::routing::router::RouteParametersConfig;
use ldk_node::lightning_invoice::{Bolt11Invoice, Currency, ParseOrSemanticError};
use ldk_node::lightning_types::payment::PaymentHash;
use ldk_node::payment::{PaymentDetails, PaymentDirection, PaymentStatus};
use ldk_node::{Node, NodeError};
use tender_core::amount::Msat;
use tender_core::error::ErrorKind;
use tender_core::fee_limit::MaxRoutingFee;
use tender_core::network::Network;
use tender_core::send::{self, Amount, AmountError};
use tokio::runtime::Handle;
use tokio::task::{JoinError, JoinHandle};

use crate::store::{Store, StoreError};
use crate::{Channels, RgsUrl, Wallet, joined};

/// Why LDK gave up on a payment, as it said, if it said.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Reason(pub(crate) Option<PaymentFailureReason>);

impl Reason {
    /// Every reason [`Reason::code`] names, for reading one back; a reason LDK adds goes in
    /// both.
    const EVERY: [Self; 11] = [
        Self(None),
        Self(Some(PaymentFailureReason::BlindedPathCreationFailed)),
        Self(Some(PaymentFailureReason::InvoiceRequestExpired)),
        Self(Some(PaymentFailureReason::InvoiceRequestRejected)),
        Self(Some(PaymentFailureReason::PaymentExpired)),
        Self(Some(PaymentFailureReason::RecipientRejected)),
        Self(Some(PaymentFailureReason::RetriesExhausted)),
        Self(Some(PaymentFailureReason::RouteNotFound)),
        Self(Some(PaymentFailureReason::UnexpectedError)),
        Self(Some(PaymentFailureReason::UnknownRequiredFeatures)),
        Self(Some(PaymentFailureReason::UserAbandoned)),
    ];

    /// The reason's name, in `snake_case`; `unknown` where LDK gave none.
    pub fn code(&self) -> &'static str {
        match self.0 {
            None => "unknown",
            Some(PaymentFailureReason::BlindedPathCreationFailed) => "blinded_path_creation_failed",
            Some(PaymentFailureReason::InvoiceRequestExpired) => "invoice_request_expired",
            Some(PaymentFailureReason::InvoiceRequestRejected) => "invoice_request_rejected",
            Some(PaymentFailureReason::PaymentExpired) => "payment_expired",
            Some(PaymentFailureReason::RecipientRejected) => "recipient_rejected",
            Some(PaymentFailureReason::RetriesExhausted) => "retries_exhausted",
            Some(PaymentFailureReason::RouteNotFound) => "route_not_found",
            Some(PaymentFailureReason::UnexpectedError) => "unexpected_error",
            Some(PaymentFailureReason::UnknownRequiredFeatures) => "unknown_required_features",
            Some(PaymentFailureReason::UserAbandoned) => "user_abandoned",
        }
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
        Self::EVERY
            .into_iter()
            .find(|reason| reason.code() == code)
            .ok_or_else(|| NotReason(code.to_string()))
    }
}

/// Parsing a BOLT11 invoice off the async worker threads failed.
#[derive(Debug, thiserror::Error)]
pub enum ParseInvoiceError {
    #[error("the invoice does not parse")]
    Invalid(#[source] ParseOrSemanticError),
    #[error("parsing the invoice: the runtime shut down")]
    Shutdown(#[source] JoinError),
}

impl ParseInvoiceError {
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::Invalid(_) => ErrorKind::Rule,
            Self::Shutdown(_) => ErrorKind::Transient,
        }
    }
}

async fn parse_invoice_on(
    runtime: &Handle,
    raw: String,
) -> Result<Bolt11Invoice, ParseInvoiceError> {
    joined(runtime.spawn_blocking(move || Bolt11Invoice::from_str(raw.trim())))
        .await
        .map_err(ParseInvoiceError::Shutdown)?
        .map_err(ParseInvoiceError::Invalid)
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
    #[error("the record of why payment {payment_hash} failed names no reason")]
    FailureCorrupt {
        payment_hash: PaymentHash,
        #[source]
        source: NotReason,
    },
    #[error("the record of why payment {payment_hash} failed is not text")]
    FailureNotText { payment_hash: PaymentHash },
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
        currency: Currency,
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
    /// The node refused the send as it began; for no route, LDK does not say which limit.
    #[error("sending payment {payment_hash} within {max_fee}")]
    Send {
        payment_hash: PaymentHash,
        max_fee: MaxRoutingFee,
        #[source]
        source: NodeError,
    },
    #[error("sending payment {payment_hash}: the runtime shut down")]
    Shutdown {
        payment_hash: PaymentHash,
        #[source]
        source: JoinError,
    },
    #[error(transparent)]
    Store(StoreError),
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
            | Self::AmountZero { .. }
            | Self::Expired { .. }
            | Self::OtherNetwork { .. }
            | Self::OwnInvoice { .. }
            | Self::Send { .. } => ErrorKind::Rule,
            Self::Duplicate { .. } | Self::DuplicateRaced { .. } | Self::NoChannel { .. } => {
                ErrorKind::State
            }
            Self::FailureCorrupt { .. }
            | Self::FailureNotText { .. }
            | Self::Payment { .. }
            | Self::Store(_) => ErrorKind::Internal,
            Self::NoSnapshot { .. }
            | Self::NotRunning { .. }
            | Self::ReadShutdown { .. }
            | Self::Shutdown { .. }
            | Self::Unusable { .. } => ErrorKind::Transient,
        }
    }
}

/// Whether a send is the first to its invoice or tries a failed one again.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Attempt {
    Again,
    First,
}

/// Where a send is in its life: pending, then succeeded or failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SendState {
    /// Why its latest attempt failed, as LDK gave it; unknown for a send the node refused as it
    /// began, or whose record is lost.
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

fn record(payment_hash: PaymentHash, details: Option<&PaymentDetails>) -> Record {
    match details {
        None => Record::Nothing,
        Some(details) if details.direction == PaymentDirection::Inbound => Record::Inbound,
        Some(details) => Record::Sent(Payment {
            payment_hash,
            amount: details.amount_msat.map(Msat),
            state: match details.status {
                PaymentStatus::Failed => SendState::Failed { reason: None },
                PaymentStatus::Pending => SendState::Pending,
                PaymentStatus::Succeeded => SendState::Succeeded {
                    fee: details.fee_paid_msat.map(Msat),
                },
            },
        }),
    }
}

/// The BOLT 11 currency of an invoice of `network`.
fn currency(network: Network) -> Currency {
    match network {
        Network::Regtest => Currency::Regtest,
        Network::Signet => Currency::Signet,
    }
}

/// Refuses an invoice of `invoice_currency` unless it is `network`'s; LDK checks no invoice's
/// currency (spec 01, Evidence).
fn on_network(
    payment_hash: PaymentHash,
    network: Network,
    invoice_currency: Currency,
) -> Result<(), PayError> {
    if invoice_currency == currency(network) {
        Ok(())
    } else {
        Err(PayError::OtherNetwork {
            payment_hash,
            currency: invoice_currency,
            network,
        })
    }
}

/// How a send to an invoice holding `record` may begin.
fn attempt(payment_hash: PaymentHash, record: Record) -> Result<Attempt, PayError> {
    match record {
        Record::Inbound => Err(PayError::OwnInvoice { payment_hash }),
        Record::Nothing => Ok(Attempt::First),
        Record::Sent(Payment {
            state: SendState::Failed { .. },
            ..
        }) => Ok(Attempt::Again),
        Record::Sent(Payment { state, .. }) => Err(PayError::Duplicate {
            payment_hash,
            state,
        }),
    }
}

/// Translates a `Node::payment` failure into the library's error.
fn read_error(payment_hash: PaymentHash, source: NodeError) -> PayError {
    match source {
        NodeError::NotRunning => PayError::NotRunning {
            payment_hash,
            source,
        },
        source => PayError::Payment {
            payment_hash,
            source,
        },
    }
}

fn snapshot_applied(node: &Node) -> bool {
    node.status().latest_rgs_snapshot_timestamp.is_some()
}

/// Translates the node's refusal of a send into the library's error; `sync_failure` is why a
/// first snapshot could not be synced from `rgs_url`, if none is applied.
fn refused(
    payment_hash: PaymentHash,
    max_fee: MaxRoutingFee,
    rgs_url: &RgsUrl,
    sync_failure: Option<NodeError>,
    source: NodeError,
) -> PayError {
    match (source, sync_failure) {
        (source @ NodeError::DuplicatePayment, _) => PayError::DuplicateRaced {
            payment_hash,
            max_fee,
            source,
        },
        (source @ NodeError::NotRunning, _) => PayError::NotRunning {
            payment_hash,
            source,
        },
        (NodeError::RouteNotFound, Some(sync_failure)) => PayError::NoSnapshot {
            payment_hash,
            max_fee,
            rgs_url: rgs_url.clone(),
            source: sync_failure,
        },
        (source, _) => PayError::Send {
            payment_hash,
            max_fee,
            source,
        },
    }
}

/// Why the latest attempt at the send for `payment_hash` failed, as recorded; blocking.
fn recorded_failure(store: &Store, payment_hash: PaymentHash) -> Result<Option<Reason>, PayError> {
    let Some(code) = store.send_failure(payment_hash).map_err(PayError::Store)? else {
        return Ok(None);
    };
    String::from_utf8(code)
        .map_err(|_| PayError::FailureNotText { payment_hash })?
        .parse()
        .map(Some)
        .map_err(|source| PayError::FailureCorrupt {
            payment_hash,
            source,
        })
}

enum SendFailure {
    Node(NodeError),
    Store(StoreError),
}

async fn recheck_after_wait<F, Fut>(
    payment_hash: PaymentHash,
    waited: bool,
    initial: Attempt,
    is_expired: impl FnOnce() -> bool,
    record: F,
) -> Result<Attempt, PayError>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<Record, PayError>>,
{
    if !waited {
        return Ok(initial);
    }
    if is_expired() {
        return Err(PayError::Expired { payment_hash });
    }
    attempt(payment_hash, record().await?)
}

impl Wallet {
    /// What the store holds under the payment ID LDK Node gives a send to the invoice for
    /// `payment_hash`.
    async fn record(&self, payment_hash: PaymentHash) -> Result<Record, PayError> {
        let payment_id = PaymentId(payment_hash.0);
        let details = self
            .blocking(move |node| node.payment(&payment_id))
            .await
            .map_err(|source| PayError::ReadShutdown {
                payment_hash,
                source,
            })?
            .map_err(|source| read_error(payment_hash, source))?;
        Ok(record(payment_hash, details.as_ref()))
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

    /// Parses a BOLT11 invoice on the blocking pool, trimming surrounding whitespace.
    ///
    /// # Errors
    ///
    /// The text is not a valid BOLT11 invoice, or the runtime shuts down.
    pub async fn parse_invoice(&self, raw: String) -> Result<Bolt11Invoice, ParseInvoiceError> {
        parse_invoice_on(&self.runtime, raw).await
    }

    /// The send to the invoice for `payment_hash`, as the node's store has it, with why its
    /// latest attempt failed as the wallet recorded it; `None` if the wallet sent none.
    ///
    /// # Errors
    ///
    /// The node's payment store cannot be read, the wallet's record of why it failed cannot be
    /// read, is not text or names no reason, or the runtime shuts down.
    pub async fn payment(&self, payment_hash: PaymentHash) -> Result<Option<Payment>, PayError> {
        let payment_id = PaymentId(payment_hash.0);
        let store = self.store.clone();
        self.blocking(move |node| {
            let details = node
                .payment(&payment_id)
                .map_err(|source| read_error(payment_hash, source))?;
            Ok(match record(payment_hash, details.as_ref()) {
                Record::Inbound | Record::Nothing => None,
                Record::Sent(Payment {
                    state: SendState::Failed { .. },
                    amount,
                    ..
                }) => Some(Payment {
                    payment_hash,
                    amount,
                    state: SendState::Failed {
                        reason: recorded_failure(&store, payment_hash)?,
                    },
                }),
                Record::Sent(payment) => Some(payment),
            })
        })
        .await
        .map_err(|source| PayError::ReadShutdown {
            payment_hash,
            source,
        })?
    }

    /// Sends to `invoice`, naming `amount` only for an invoice that names none, with routing
    /// fees held to `max_fee`, else to the configured limit, else to the default for the amount;
    /// returns once the node has accepted the send, not once it settles. A send whose earlier
    /// attempt failed is tried again. A send the node refuses at once, for no route among others,
    /// it records as failed. With no snapshot of the network applied, it first syncs one, and
    /// sends on the invoice's route hints if that fails.
    ///
    /// # Errors
    ///
    /// The invoice is of another network, a send to it is pending or succeeded, it is the
    /// wallet's own, the amount is named where the invoice names its own or missing or zero
    /// where it names none, the invoice has expired, there is no usable channel, the record of why an earlier attempt
    /// failed cannot be removed, the node refuses the send (naming the RGS server if no snapshot
    /// could be synced), the store cannot be read, or the runtime shuts down.
    pub async fn send(
        &self,
        invoice: Bolt11Invoice,
        amount: Option<Msat>,
        max_fee: Option<MaxRoutingFee>,
    ) -> Result<Attempt, PayError> {
        let payment_hash = invoice.payment_hash();
        on_network(payment_hash, self.network, invoice.currency())?;
        // Before the amount and expiry checks, so a send repeated after its invoice expired
        // still finds the one it repeats.
        let initial_attempt = attempt(payment_hash, self.record(payment_hash).await?)?;
        let amount =
            send::amount(invoice.amount_milli_satoshis().map(Msat), amount).map_err(|error| {
                match error {
                    AmountError::Given { invoice, given } => PayError::AmountGiven {
                        payment_hash,
                        invoice,
                        given,
                    },
                    AmountError::Missing => PayError::AmountMissing { payment_hash },
                    AmountError::Zero => PayError::AmountZero { payment_hash },
                }
            })?;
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
        let waited_channel = match self
            .wait_channels(initial_channels)
            .await
            .map_err(shutdown)?
        {
            Channels::None => return Err(PayError::NoChannel { payment_hash }),
            Channels::Unusable { waited } => {
                return Err(PayError::Unusable {
                    payment_hash,
                    waited,
                });
            }
            Channels::Usable { waited, .. } => waited,
        };
        let (sync_failure, waited_sync) = match syncing {
            None => (None, false),
            Some(task) => (joined(task).await.map_err(shutdown)?, true),
        };
        // Again, after any wait: the invoice can expire, and another send can begin.
        let attempt = recheck_after_wait(
            payment_hash,
            waited_channel || waited_sync,
            initial_attempt,
            || invoice.is_expired(),
            || self.record(payment_hash),
        )
        .await?;
        let route = RouteParametersConfig {
            max_total_routing_fee_msat: Some(max_fee.0.0),
            ..RouteParametersConfig::default()
        };
        let store = (attempt == Attempt::Again).then(|| self.store.clone());
        let outcome = self
            .blocking(move |node| {
                if let Some(store) = store {
                    // Gone before LDK can fail this attempt, so no reason outlives the attempt it was for.
                    store
                        .forget_send_failure(payment_hash)
                        .map_err(SendFailure::Store)?;
                }
                match amount {
                    Amount::Given(amount) => {
                        node.bolt11_payment()
                            .send_using_amount(&invoice, amount.0, Some(route))
                    }
                    Amount::Invoice(_) => node.bolt11_payment().send(&invoice, Some(route)),
                }
                .map_err(SendFailure::Node)
            })
            .await
            .map_err(shutdown)?;
        match outcome {
            Err(SendFailure::Node(source)) => {
                // Another sync may have applied one since.
                let sync_failure = sync_failure.filter(|_| !snapshot_applied(&self.node));
                Err(refused(
                    payment_hash,
                    max_fee,
                    &self.rgs_url,
                    sync_failure,
                    source,
                ))
            }
            Err(SendFailure::Store(source)) => Err(PayError::Store(source)),
            Ok(_) => Ok(attempt),
        }
    }
}

#[cfg(test)]
mod tests {
    use ldk_node::payment::PaymentKind;

    use super::*;

    const HASH: PaymentHash = PaymentHash([1; 32]);

    fn outbound(status: PaymentStatus, amount_msat: Option<u64>) -> PaymentDetails {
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
            Some(SendState::Failed { reason: None })
        );
        assert_eq!(
            state(PaymentStatus::Succeeded),
            Some(SendState::Succeeded {
                fee: Some(Msat(1_000))
            })
        );
    }

    #[test]
    fn a_first_send_is_first_and_one_after_a_failure_is_again() {
        assert!(matches!(attempt(HASH, Record::Nothing), Ok(Attempt::First)));
        let failed = record(HASH, Some(&outbound(PaymentStatus::Failed, Some(1))));
        assert!(matches!(attempt(HASH, failed), Ok(Attempt::Again)));
    }

    #[test]
    fn a_send_pending_or_succeeded_is_not_sent_again() {
        for status in [PaymentStatus::Pending, PaymentStatus::Succeeded] {
            let earlier = record(HASH, Some(&outbound(status, Some(1))));
            assert!(matches!(
                attempt(HASH, earlier),
                Err(PayError::Duplicate { .. })
            ));
        }
    }

    #[test]
    fn a_send_to_an_invoice_the_wallet_made_is_refused() {
        let mut received = outbound(PaymentStatus::Succeeded, Some(1));
        received.direction = PaymentDirection::Inbound;
        assert_eq!(record(HASH, Some(&received)), Record::Inbound);
        assert!(matches!(
            attempt(HASH, Record::Inbound),
            Err(PayError::OwnInvoice { .. })
        ));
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
                    assert!(
                        matches!(
                            checked,
                            Err(PayError::OtherNetwork { payment_hash, currency, network: refused })
                                if payment_hash == HASH
                                    && currency == invoice_currency
                                    && refused == network
                        ),
                        "{network} {invoice_currency}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_reason_reads_back_from_its_name() {
        for reason in Reason::EVERY {
            assert_eq!(reason.code().parse(), Ok(reason), "{}", reason.code());
        }
        assert_eq!(
            "no_such_reason".parse::<Reason>(),
            Err(NotReason("no_such_reason".to_string()))
        );
    }

    fn store(name: &str) -> (crate::temp_data_dir::TempDataDir, Store) {
        crate::temp_data_dir::TempDataDir::with_store(name)
    }

    #[test]
    fn a_send_record_naming_no_reason_is_refused() {
        let (_dir, store) = store("send-failure-corrupt");
        store.execute(&format!(
            "INSERT INTO sends (payment_hash, failure) VALUES (x'{}', 'no_such_reason')",
            "01".repeat(32)
        ));
        assert!(matches!(
            recorded_failure(&store, HASH),
            Err(PayError::FailureCorrupt { .. })
        ));
    }

    #[test]
    fn a_send_record_that_is_not_text_is_refused_as_such() {
        let (_dir, store) = store("send-failure-binary");
        store.execute(&format!(
            "INSERT INTO sends (payment_hash, failure) VALUES (x'{}', CAST(x'ff' AS TEXT))",
            "01".repeat(32)
        ));
        assert!(matches!(
            recorded_failure(&store, HASH),
            Err(PayError::FailureNotText { .. })
        ));
    }

    #[test]
    fn a_failure_recorded_for_a_send_reads_back() {
        let (_dir, store) = store("send-failure");
        assert_eq!(recorded_failure(&store, HASH).unwrap(), None);
        let reason = Reason(Some(PaymentFailureReason::RouteNotFound));
        store.set_send_failure(HASH, reason).unwrap();
        assert_eq!(recorded_failure(&store, HASH).unwrap(), Some(reason));
    }

    #[test]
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
                PayError::FailureCorrupt {
                    payment_hash: HASH,
                    source: NotReason("bad".to_string()),
                },
                ErrorKind::Internal,
            ),
            (
                PayError::FailureNotText { payment_hash: HASH },
                ErrorKind::Internal,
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
                PayError::Send {
                    payment_hash: HASH,
                    max_fee,
                    source: NodeError::PaymentSendingFailed,
                },
                ErrorKind::Rule,
            ),
            (
                PayError::Shutdown {
                    payment_hash: HASH,
                    source: crate::cancelled(),
                },
                ErrorKind::Transient,
            ),
            (
                PayError::Store(StoreError::Newer {
                    path: "/wallet/wallet.sqlite".to_string(),
                    found: 2,
                    known: 1,
                }),
                ErrorKind::Internal,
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

    #[test]
    fn no_route_after_a_failed_first_snapshot_names_the_rgs_server() {
        let error = refused(
            HASH,
            MaxRoutingFee(Msat(1)),
            &rgs_url(),
            Some(NodeError::GossipUpdateTimeout),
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
        let send = |sync_failure, source| {
            refused(
                HASH,
                MaxRoutingFee(Msat(1)),
                &rgs_url(),
                sync_failure,
                source,
            )
        };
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
    fn parse_invoice_trims_and_parses_on_the_blocking_pool() {
        use ldk_node::bitcoin::secp256k1::{Secp256k1, SecretKey};
        use ldk_node::lightning_invoice::InvoiceBuilder;
        use ldk_node::lightning_types::payment::PaymentSecret;

        let secp = Secp256k1::new();
        let key = SecretKey::from_slice(&[0x42; 32]).unwrap();
        let expected = InvoiceBuilder::new(Currency::Regtest)
            .description("coffee".to_string())
            .payment_hash(HASH)
            .payment_secret(PaymentSecret([8; 32]))
            .current_timestamp()
            .min_final_cltv_expiry_delta(144)
            .build_signed(|digest| secp.sign_ecdsa_recoverable(digest, &key))
            .unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let parsed = parse_invoice_on(runtime.handle(), format!("  {expected}\n"))
                .await
                .unwrap();
            assert_eq!(parsed, expected);

            let invalid = parse_invoice_on(runtime.handle(), "lnbcrt1nonsense".to_string())
                .await
                .unwrap_err();
            assert!(matches!(invalid, ParseInvoiceError::Invalid(_)));
            assert_eq!(invalid.kind(), ErrorKind::Rule);
        });
        assert_eq!(
            ParseInvoiceError::Shutdown(crate::cancelled()).kind(),
            ErrorKind::Transient
        );
    }

    #[test]
    fn send_rechecks_expiry_and_record_only_after_a_wait() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let mut expiry_checks = 0_usize;
            let mut record_checks = 0_usize;
            let warm = recheck_after_wait(
                HASH,
                false,
                Attempt::Again,
                || {
                    expiry_checks += 1;
                    true
                },
                || {
                    record_checks += 1;
                    async { Ok(Record::Nothing) }
                },
            )
            .await
            .unwrap();
            assert_eq!(warm, Attempt::Again);
            assert_eq!(expiry_checks, 0);
            assert_eq!(record_checks, 0);

            let expired = recheck_after_wait(
                HASH,
                true,
                Attempt::First,
                || true,
                || async { unreachable!("expired before record check") },
            )
            .await;
            assert!(matches!(
                expired,
                Err(PayError::Expired { payment_hash: HASH })
            ));

            let pending = record(HASH, Some(&outbound(PaymentStatus::Pending, Some(1))));
            let raced = recheck_after_wait(
                HASH,
                true,
                Attempt::First,
                || false,
                || async { Ok(pending) },
            )
            .await;
            assert!(matches!(
                raced,
                Err(PayError::Duplicate {
                    payment_hash: HASH,
                    state: SendState::Pending,
                })
            ));

            let failed = record(HASH, Some(&outbound(PaymentStatus::Failed, Some(1))));
            let retried = recheck_after_wait(
                HASH,
                true,
                Attempt::First,
                || false,
                || async { Ok(failed) },
            )
            .await
            .unwrap();
            assert_eq!(retried, Attempt::Again);
        });
    }
}
