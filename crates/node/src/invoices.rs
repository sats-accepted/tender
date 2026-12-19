//! Spec 01, Invoices and sends: the wallet's record of each invoice it makes, in the wallet's
//! store, with why its latest payment was failed back, and what an invoice is now.

use std::str::FromStr;
use std::time::{Duration, SystemTime, SystemTimeError, UNIX_EPOCH};

use ldk_node::lightning_invoice::{
    Bolt11Invoice, Bolt11InvoiceDescriptionRef, DEFAULT_EXPIRY_TIME, ParseOrSemanticError,
    SignedRawBolt11Invoice,
};
use ldk_node::lightning_types::payment::PaymentHash;
use ldk_node::payment::InboundPaymentLookup;
use ldk_node::{Node, NodeError};
use tender_core::error::ErrorKind;
use tender_core::invoice::{InvoiceState as CoreState, Paid, deadline, state};
use tokio::task::JoinError;

use crate::Wallet;
use crate::kv::KvError;
use crate::receive::{LookupArrival, arrival_from_lookup};
use crate::store::{FailureUpdate, InvoiceRow, Store, StoreError};
use crate::wait::{FailedBack, NotFailedBack};

#[derive(Debug, thiserror::Error)]
pub enum InvoiceError {
    #[error("a payment to invoice {payment_hash} is being claimed")]
    ClaimInProgress { payment_hash: PaymentHash },
    #[error("reading invoice {payment_hash}: the clock is before the Unix epoch")]
    Clock {
        payment_hash: PaymentHash,
        #[source]
        source: SystemTimeError,
    },
    #[error("the record of invoice {payment_hash} holds no invoice")]
    Corrupt {
        payment_hash: PaymentHash,
        #[source]
        source: ParseOrSemanticError,
    },
    #[error("the record of invoice {payment_hash} holds no reason a payment was failed back")]
    CorruptFailure {
        payment_hash: PaymentHash,
        #[source]
        source: NotFailedBack,
    },
    #[error("the record of invoice {payment_hash} holds invoice {recorded}")]
    Mismatched {
        payment_hash: PaymentHash,
        recorded: PaymentHash,
    },
    #[error("reading the node's payments for invoice {payment_hash}: the node is not running")]
    NotRunning {
        payment_hash: PaymentHash,
        #[source]
        source: NodeError,
    },
    #[error("the record of invoice {payment_hash} is not text")]
    NotText { payment_hash: PaymentHash },
    #[error("reading the node's payments for invoice {payment_hash}")]
    Payments {
        payment_hash: PaymentHash,
        #[source]
        source: NodeError,
    },
    #[error("reading invoice {payment_hash}: the runtime shut down")]
    Shutdown {
        payment_hash: PaymentHash,
        #[source]
        source: JoinError,
    },
    #[error(transparent)]
    Store(StoreError),
    #[error("invoice {payment_hash} was paid but the node recorded no amount for it")]
    Unrecorded { payment_hash: PaymentHash },
}

impl InvoiceError {
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::ClaimInProgress { .. } | Self::NotRunning { .. } | Self::Shutdown { .. } => {
                ErrorKind::Transient
            }
            Self::Clock { .. }
            | Self::Corrupt { .. }
            | Self::CorruptFailure { .. }
            | Self::Mismatched { .. }
            | Self::NotText { .. }
            | Self::Payments { .. }
            | Self::Store(_)
            | Self::Unrecorded { .. } => ErrorKind::Internal,
        }
    }
}

/// What an invoice is when read.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InvoiceState {
    Expired,
    Open {
        /// Why its latest payment was failed back.
        failure: Option<FailedBack>,
    },
    Paid(Paid),
}

impl InvoiceState {
    /// The invoice in `state`, with the `recorded` failure only if it is open.
    fn new(state: CoreState, recorded: Option<FailedBack>) -> Self {
        match state {
            CoreState::Expired => Self::Expired,
            CoreState::Open => Self::Open { failure: recorded },
            CoreState::Paid(paid) => Self::Paid(paid),
        }
    }
}

/// An invoice the wallet made, and its state when it was read.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Invoice {
    bolt11: Bolt11Invoice,
    raw: String,
    state: InvoiceState,
}

impl Invoice {
    pub fn new(bolt11: Bolt11Invoice, state: InvoiceState) -> Self {
        let raw = bolt11.to_string();
        Self { bolt11, raw, state }
    }

    pub(crate) fn from_raw(bolt11: Bolt11Invoice, raw: String, state: InvoiceState) -> Self {
        Self { bolt11, raw, state }
    }

    pub fn bolt11(&self) -> &Bolt11Invoice {
        &self.bolt11
    }

    /// The BOLT11 text as stored or encoded.
    pub fn as_str(&self) -> &str {
        &self.raw
    }

    pub fn state(&self) -> InvoiceState {
        self.state
    }

    /// The description as its maker gave it, which the description's `Display` would alter.
    pub fn description(&self) -> String {
        match self.bolt11.description() {
            Bolt11InvoiceDescriptionRef::Direct(description) => description.as_inner().0.clone(),
            // The wallet makes none; a hash describes nothing to show.
            Bolt11InvoiceDescriptionRef::Hash(_) => String::new(),
        }
    }
}

/// Records `invoice`, which the wallet made, so it survives a crash once this returns;
/// blocking.
pub(crate) fn record(store: &Store, invoice: &Bolt11Invoice) -> Result<(), StoreError> {
    store.add_invoice(invoice.payment_hash(), &invoice.to_string())
}

/// The invoice recorded for `payment_hash`, its stored BOLT11 text, and the failure recorded
/// with it; blocking.
fn recorded(
    store: &Store,
    payment_hash: PaymentHash,
) -> Result<Option<(Bolt11Invoice, String, Option<FailedBack>)>, InvoiceError> {
    let Some(InvoiceRow { bolt11, failure }) =
        store.invoice(payment_hash).map_err(InvoiceError::Store)?
    else {
        return Ok(None);
    };
    let text = |bytes: Vec<u8>| {
        String::from_utf8(bytes).map_err(|_| InvoiceError::NotText { payment_hash })
    };
    let (raw, failure) = (text(bolt11)?, failure.map(text).transpose()?);
    let invoice = Bolt11Invoice::from_str(&raw).map_err(|source| InvoiceError::Corrupt {
        payment_hash,
        source,
    })?;
    if invoice.payment_hash() != payment_hash {
        return Err(InvoiceError::Mismatched {
            payment_hash,
            recorded: invoice.payment_hash(),
        });
    }
    let failure = failure
        .as_deref()
        .map(str::parse)
        .transpose()
        .map_err(|source| InvoiceError::CorruptFailure {
            payment_hash,
            source,
        })?;
    Ok(Some((invoice, raw, failure)))
}

/// Validates a stored invoice row with the same full checks as [`recorded`]: UTF-8, BOLT11
/// syntax, semantic and signature checks, `payment_hash` equality, and `failure` parsing.
fn parse_valid_row(
    payment_hash: PaymentHash,
    InvoiceRow { bolt11, failure }: InvoiceRow,
) -> Option<(Bolt11Invoice, Option<FailedBack>)> {
    let raw = String::from_utf8(bolt11).ok()?;
    let invoice = Bolt11Invoice::from_str(&raw).ok()?;
    if invoice.payment_hash() != payment_hash {
        return None;
    }
    let failure = match failure {
        None => None,
        Some(bytes) => Some(String::from_utf8(bytes).ok()?.parse().ok()?),
    };
    Some((invoice, failure))
}

/// Duration since the Unix epoch when `signed` expires, matching `Bolt11Invoice::expires_at`.
fn signed_expires_at(signed: &SignedRawBolt11Invoice) -> Option<Duration> {
    let expiry = signed
        .expiry_time()
        .map_or(Duration::from_secs(DEFAULT_EXPIRY_TIME), |expiry| {
            *expiry.as_duration()
        });
    signed
        .raw_invoice()
        .data
        .timestamp
        .as_duration_since_epoch()
        .checked_add(expiry)
}

/// The watch deadline of a stored row at `now`, skipping already-expired rows before running
/// ECDSA signature and semantic checks on rows that would be watched.
fn open_deadline_of(
    payment_hash: PaymentHash,
    InvoiceRow { bolt11, failure }: InvoiceRow,
    now: Duration,
) -> Option<Duration> {
    let raw = String::from_utf8(bolt11).ok()?;
    let signed = SignedRawBolt11Invoice::from_str(&raw).ok()?;
    if signed.payment_hash() != Some(&payment_hash) {
        return None;
    }
    let ends = signed_expires_at(&signed).and_then(deadline)?;
    if now > ends {
        return None;
    }
    let invoice = Bolt11Invoice::from_signed(signed).ok()?;
    if invoice.payment_hash() != payment_hash {
        return None;
    }
    if let Some(bytes) = failure {
        let text = String::from_utf8(bytes).ok()?;
        text.parse::<FailedBack>().ok()?;
    }
    Some(ends)
}

/// The state now of the recorded invoice `bolt11`.
fn state_of_with(
    bolt11: &Bolt11Invoice,
    now: impl FnOnce() -> Result<Duration, SystemTimeError>,
    lookup: impl FnOnce(&PaymentHash) -> Result<InboundPaymentLookup, NodeError>,
) -> Result<CoreState, InvoiceError> {
    let payment_hash = bolt11.payment_hash();
    let arrived = lookup(&payment_hash).map_err(|source| match source {
        NodeError::NotRunning => InvoiceError::NotRunning {
            payment_hash,
            source,
        },
        source => InvoiceError::Payments {
            payment_hash,
            source,
        },
    })?;
    let paid = match arrival_from_lookup(arrived, payment_hash) {
        LookupArrival::ClaimInProgress => {
            return Err(InvoiceError::ClaimInProgress { payment_hash });
        }
        LookupArrival::Claimed(paid) => Some(paid),
        LookupArrival::None => None,
        LookupArrival::Unrecorded => return Err(InvoiceError::Unrecorded { payment_hash }),
    };
    let now = now().map_err(|source| InvoiceError::Clock {
        payment_hash,
        source,
    })?;
    Ok(state(bolt11.expires_at(), now, paid))
}

/// The state now of the recorded invoice `bolt11`; blocking.
fn state_of(node: &Node, bolt11: &Bolt11Invoice) -> Result<CoreState, InvoiceError> {
    state_of_with(
        bolt11,
        || SystemTime::now().duration_since(UNIX_EPOCH),
        |hash| node.inbound_payment_by_hash(hash),
    )
}

/// The invoice for `payment_hash` the wallet made, as it is now; blocking.
pub(crate) fn read(
    node: &Node,
    store: &Store,
    payment_hash: PaymentHash,
) -> Result<Option<Invoice>, InvoiceError> {
    let Some((bolt11, raw, failure)) = recorded(store, payment_hash)? else {
        return Ok(None);
    };
    let state = InvoiceState::new(state_of(node, &bolt11)?, failure);
    Ok(Some(Invoice::from_raw(bolt11, raw, state)))
}

/// What happened to a payment for an invoice, as the wallet's records take it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Change {
    FailedBack(FailedBack),
    Received,
}

/// What to do to an invoice's record.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Rewrite {
    /// Write it without the failure it holds.
    Clear,
    Keep,
    /// Write it with this failure.
    Record(FailedBack),
}

/// What to do to an invoice's record, given the failure it holds and what happened. A read
/// shows a failure only while the invoice is open, so the record need not know its state.
fn rewrite(recorded: Option<FailedBack>, change: Change) -> Rewrite {
    match (change, recorded) {
        (Change::FailedBack(reason), Some(held)) if reason == held => Rewrite::Keep,
        (Change::FailedBack(reason), _) => Rewrite::Record(reason),
        (Change::Received, None) => Rewrite::Keep,
        (Change::Received, Some(_)) => Rewrite::Clear,
    }
}

/// The wallet's records could not be read or written, so a change to them is not recorded.
#[derive(Debug, thiserror::Error)]
pub enum RecordError {
    #[error(transparent)]
    Kv(KvError),
    #[error("reading the node's payments to tell which invoices are open")]
    Payments(#[source] NodeError),
    #[error(transparent)]
    Store(StoreError),
}

/// Records `change` to the invoice for `payment_hash`, if the wallet made one; blocking. A
/// record that is not one is left as it is, for a read of the invoice to report.
pub(crate) fn change(
    store: &Store,
    payment_hash: PaymentHash,
    change: Change,
) -> Result<(), RecordError> {
    store
        .update_invoice_failure(payment_hash, |row| {
            let Some((_, recorded)) = row.and_then(|row| parse_valid_row(payment_hash, row)) else {
                return FailureUpdate::Keep;
            };
            match rewrite(recorded, change) {
                Rewrite::Clear => FailureUpdate::Set(None),
                Rewrite::Keep => FailureUpdate::Keep,
                Rewrite::Record(reason) => FailureUpdate::Set(Some(reason)),
            }
        })
        .map_err(RecordError::Store)
}

fn open_deadlines_with(
    store: &Store,
    now: Duration,
    mut lookup: impl FnMut(&PaymentHash) -> Result<InboundPaymentLookup, NodeError>,
) -> Result<Vec<(PaymentHash, Duration)>, RecordError> {
    let rows = store.all_invoices().map_err(RecordError::Store)?;
    // The cheap test first, as most invoices ended long ago.
    rows.into_iter()
        .filter_map(|(payment_hash, row)| {
            open_deadline_of(payment_hash, row, now).map(|ends| (payment_hash, ends))
        })
        .filter_map(|(payment_hash, ends)| {
            match lookup(&payment_hash).map_err(RecordError::Payments) {
                Err(error) => Some(Err(error)),
                Ok(found) => match arrival_from_lookup(found, payment_hash) {
                    LookupArrival::ClaimInProgress | LookupArrival::None => {
                        Some(Ok((payment_hash, ends)))
                    }
                    LookupArrival::Claimed(_) | LookupArrival::Unrecorded => None,
                },
            }
        })
        .collect()
}

/// Deadlines of open invoices since the Unix epoch at `now`; blocking. Corrupt or missing
/// records are passed over for a read to report.
pub(crate) fn open_deadlines(
    node: &Node,
    store: &Store,
    now: Duration,
) -> Result<Vec<(PaymentHash, Duration)>, RecordError> {
    open_deadlines_with(store, now, |hash| node.inbound_payment_by_hash(hash))
}

/// What a check of an invoice past its deadline found.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Expiry {
    /// Paid, claim in progress, or not an invoice the wallet can read: no end to raise, and
    /// nothing to watch.
    Ended,
    Expired,
    /// Still open by the clock, which may have stepped back: watch it until this deadline.
    Open(Duration),
}

/// The failure that cut an expiry batch short, naming every invoice left unresolved by it.
#[derive(Debug)]
pub(crate) struct ExpiryBatchError {
    pub(crate) payment_hashes: Vec<PaymentHash>,
    pub(crate) source: RecordError,
}

/// The outcomes resolved in a batch before any error, plus the error if part of the batch failed.
#[derive(Debug)]
pub(crate) struct BatchExpiry {
    pub(crate) outcomes: Vec<(PaymentHash, Expiry)>,
    pub(crate) error: Option<ExpiryBatchError>,
}

fn expired_batch_with(
    store: &Store,
    due: &[PaymentHash],
    now: impl FnOnce() -> Option<Duration>,
    mut lookup: impl FnMut(&PaymentHash) -> Result<InboundPaymentLookup, NodeError>,
) -> BatchExpiry {
    if due.is_empty() {
        return BatchExpiry {
            outcomes: Vec::new(),
            error: None,
        };
    }
    let now = now();
    let mut outcomes = Vec::with_capacity(due.len());
    let mut remaining = due.iter().copied();
    while let Some(payment_hash) = remaining.next() {
        let row = match store.invoice(payment_hash) {
            Err(source) => {
                let payment_hashes = std::iter::once(payment_hash).chain(remaining).collect();
                return BatchExpiry {
                    outcomes,
                    error: Some(ExpiryBatchError {
                        payment_hashes,
                        source: RecordError::Store(source),
                    }),
                };
            }
            Ok(row) => row,
        };
        let outcome = match row.and_then(|row| parse_valid_row(payment_hash, row)) {
            // Gone or not a record: no end of its own to raise.
            None => Expiry::Ended,
            Some((invoice, _)) => match lookup(&payment_hash) {
                Err(source) => {
                    let payment_hashes = std::iter::once(payment_hash).chain(remaining).collect();
                    return BatchExpiry {
                        outcomes,
                        error: Some(ExpiryBatchError {
                            payment_hashes,
                            source: RecordError::Payments(source),
                        }),
                    };
                }
                Ok(found) => match arrival_from_lookup(found, payment_hash) {
                    LookupArrival::ClaimInProgress
                    | LookupArrival::Claimed(_)
                    | LookupArrival::Unrecorded => Expiry::Ended,
                    LookupArrival::None => {
                        let expires_at = invoice.expires_at();
                        now.map_or(Expiry::Ended, |now| match state(expires_at, now, None) {
                            CoreState::Expired => Expiry::Expired,
                            CoreState::Open => expires_at
                                .and_then(deadline)
                                .map_or(Expiry::Ended, Expiry::Open),
                            CoreState::Paid(_) => Expiry::Ended,
                        })
                    }
                },
            },
        };
        outcomes.push((payment_hash, outcome));
    }
    BatchExpiry {
        outcomes,
        error: None,
    }
}

/// Checks each invoice in `due` against `Node::inbound_payment_by_hash`; blocking.
pub(crate) fn expired_batch(node: &Node, store: &Store, due: &[PaymentHash]) -> BatchExpiry {
    expired_batch_with(
        store,
        due,
        || SystemTime::now().duration_since(UNIX_EPOCH).ok(),
        |hash| node.inbound_payment_by_hash(hash),
    )
}

impl Wallet {
    /// The invoice for `payment_hash` the wallet made, as it is now; `None` if it made none.
    ///
    /// # Errors
    ///
    /// Its record cannot be read or is not an invoice and a failure, a payment to it is being
    /// claimed, the node's payments cannot be read or record a claim with no amount, or the
    /// runtime shuts down.
    pub async fn invoice(
        &self,
        payment_hash: PaymentHash,
    ) -> Result<Option<Invoice>, InvoiceError> {
        let store = self.store.clone();
        self.blocking(move |node| read(node, &store, payment_hash))
            .await
            .map_err(|source| InvoiceError::Shutdown {
                payment_hash,
                source,
            })?
    }
}

#[cfg(test)]
mod tests {
    use ldk_node::bitcoin::secp256k1::{Secp256k1, SecretKey};
    use ldk_node::lightning_invoice::{Currency, InvoiceBuilder};
    use ldk_node::lightning_types::payment::PaymentSecret;

    use super::*;
    use crate::temp_data_dir::TempDataDir;

    fn invoice() -> Bolt11Invoice {
        let secp = Secp256k1::new();
        let key = SecretKey::from_slice(&[0x42; 32]).unwrap();
        InvoiceBuilder::new(Currency::Regtest)
            .description("rent\nMay".to_string())
            .payment_hash(PaymentHash([7; 32]))
            .payment_secret(PaymentSecret([8; 32]))
            .current_timestamp()
            .min_final_cltv_expiry_delta(144)
            .build_signed(|hash| secp.sign_ecdsa_recoverable(hash, &key))
            .unwrap()
    }

    fn store(name: &str) -> (TempDataDir, Store) {
        TempDataDir::with_store(name)
    }

    #[test]
    fn a_recorded_invoice_reads_back_as_it_was_made() {
        let (_dir, store) = store("recorded-invoice");
        let invoice = invoice();
        let raw = invoice.to_string();
        record(&store, &invoice).unwrap();
        assert_eq!(
            recorded(&store, invoice.payment_hash()).unwrap(),
            Some((invoice, raw, None))
        );
    }

    #[test]
    fn an_invoice_keeps_its_description_as_it_was_given() {
        let invoice = Invoice::new(invoice(), InvoiceState::Open { failure: None });
        assert_eq!(invoice.description(), "rent\nMay");
    }

    #[test]
    fn an_invoice_the_wallet_did_not_make_has_no_record() {
        let (_dir, store) = store("no-invoice");
        assert!(recorded(&store, PaymentHash([9; 32])).unwrap().is_none());
    }

    #[test]
    fn a_record_that_is_not_an_invoice_is_refused() {
        let (_dir, store) = store("corrupt-invoice");
        store
            .add_invoice(PaymentHash([9; 32]), "lnbcrt1nonsense")
            .unwrap();
        assert!(matches!(
            recorded(&store, PaymentHash([9; 32])),
            Err(InvoiceError::Corrupt { .. })
        ));
    }

    #[test]
    fn a_record_of_another_invoice_than_its_key_says_is_refused() {
        let (_dir, store) = store("mismatched-invoice");
        let key = PaymentHash([9; 32]);
        store.add_invoice(key, &invoice().to_string()).unwrap();
        assert!(matches!(
            recorded(&store, key),
            Err(InvoiceError::Mismatched { .. })
        ));
        change(&store, key, Change::FailedBack(OVERCHARGED)).unwrap();
        assert_eq!(
            store.invoice(key).unwrap().map(|row| row.failure),
            Some(None)
        );
    }

    const OVERCHARGED: FailedBack = FailedBack::Overcharged {
        withheld: tender_core::amount::Msat(2_000_000),
        quoted: tender_core::amount::Msat(1_000_000),
    };

    #[test]
    fn a_failure_recorded_with_an_invoice_reads_back_with_it() {
        let (_dir, store) = store("failed-invoice");
        let invoice = invoice();
        record(&store, &invoice).unwrap();
        change(
            &store,
            invoice.payment_hash(),
            Change::FailedBack(OVERCHARGED),
        )
        .unwrap();
        let raw = invoice.to_string();
        assert_eq!(
            recorded(&store, invoice.payment_hash()).unwrap(),
            Some((invoice.clone(), raw.clone(), Some(OVERCHARGED)))
        );
        change(&store, invoice.payment_hash(), Change::Received).unwrap();
        assert_eq!(
            recorded(&store, invoice.payment_hash()).unwrap(),
            Some((invoice, raw, None))
        );
    }

    #[test]
    fn a_failure_is_recorded_over_the_one_held_and_a_repeat_writes_nothing() {
        let other = FailedBack::Refused(crate::wait::Refusal::Other);
        let change = Change::FailedBack(OVERCHARGED);
        assert_eq!(rewrite(None, change), Rewrite::Record(OVERCHARGED));
        assert_eq!(rewrite(Some(other), change), Rewrite::Record(OVERCHARGED));
        assert_eq!(rewrite(Some(OVERCHARGED), change), Rewrite::Keep);
    }

    #[test]
    fn a_received_payment_drops_a_recorded_failure_and_writes_nothing_else() {
        assert_eq!(rewrite(Some(OVERCHARGED), Change::Received), Rewrite::Clear);
        assert_eq!(rewrite(None, Change::Received), Rewrite::Keep);
    }

    #[test]
    fn a_change_to_an_invoice_the_wallet_did_not_make_writes_nothing() {
        let (_dir, store) = store("no-invoice-change");
        change(
            &store,
            PaymentHash([9; 32]),
            Change::FailedBack(OVERCHARGED),
        )
        .unwrap();
        assert_eq!(store.all_invoices().unwrap(), Vec::new());
    }

    #[test]
    fn a_change_to_a_corrupt_record_leaves_it_for_a_read_to_report() {
        let (_dir, store) = store("corrupt-change");
        store
            .add_invoice(PaymentHash([9; 32]), "lnbcrt1nonsense")
            .unwrap();
        change(
            &store,
            PaymentHash([9; 32]),
            Change::FailedBack(OVERCHARGED),
        )
        .unwrap();
        assert_eq!(
            store.invoice(PaymentHash([9; 32])).unwrap(),
            Some(InvoiceRow {
                bolt11: b"lnbcrt1nonsense".to_vec(),
                failure: None
            })
        );
    }

    #[test]
    fn a_failure_shows_only_while_its_invoice_is_open() {
        let paid = Paid {
            received: tender_core::amount::Msat(1_000),
            withheld: tender_core::amount::Msat(0),
        };
        assert_eq!(
            InvoiceState::new(CoreState::Open, Some(OVERCHARGED)),
            InvoiceState::Open {
                failure: Some(OVERCHARGED)
            }
        );
        assert_eq!(
            InvoiceState::new(CoreState::Expired, Some(OVERCHARGED)),
            InvoiceState::Expired
        );
        assert_eq!(
            InvoiceState::new(CoreState::Paid(paid), Some(OVERCHARGED)),
            InvoiceState::Paid(paid)
        );
    }

    #[test]
    fn a_record_that_is_not_text_is_refused_and_left_as_it_is() {
        let (_dir, store) = store("not-text");
        let hash = PaymentHash([9; 32]);
        store.add_invoice(hash, "lnbcrt1").unwrap();
        store.execute(&format!(
            "UPDATE invoices SET bolt11 = CAST(x'ff' AS TEXT) WHERE payment_hash = x'{}'",
            "09".repeat(32)
        ));
        assert!(matches!(
            recorded(&store, hash),
            Err(InvoiceError::NotText { .. })
        ));
        change(&store, hash, Change::FailedBack(OVERCHARGED)).unwrap();
        assert_eq!(
            store.invoice(hash).unwrap().map(|row| row.failure),
            Some(None)
        );
    }

    #[test]
    fn a_record_whose_failure_is_no_reason_is_refused() {
        let (_dir, store) = store("corrupt-failure");
        let invoice = invoice();
        record(&store, &invoice).unwrap();
        store.execute(&format!(
            "UPDATE invoices SET failure = 'no_such_reason' WHERE payment_hash = x'{}'",
            "07".repeat(32)
        ));
        assert!(matches!(
            recorded(&store, invoice.payment_hash()),
            Err(InvoiceError::CorruptFailure { .. })
        ));
        change(
            &store,
            invoice.payment_hash(),
            Change::FailedBack(OVERCHARGED),
        )
        .unwrap();
        assert_eq!(
            store
                .invoice(invoice.payment_hash())
                .unwrap()
                .map(|row| row.failure),
            Some(Some(b"no_such_reason".to_vec()))
        );
    }

    #[test]
    fn each_invoice_error_reports_its_kind() {
        let hash = PaymentHash([7; 32]);
        let before_epoch = UNIX_EPOCH
            .duration_since(UNIX_EPOCH + Duration::from_secs(1))
            .unwrap_err();
        let corrupt = "lnbcrt1nonsense".parse::<Bolt11Invoice>().unwrap_err();
        let cases = [
            (
                InvoiceError::ClaimInProgress { payment_hash: hash },
                ErrorKind::Transient,
            ),
            (
                InvoiceError::Clock {
                    payment_hash: hash,
                    source: before_epoch,
                },
                ErrorKind::Internal,
            ),
            (
                InvoiceError::Corrupt {
                    payment_hash: hash,
                    source: corrupt,
                },
                ErrorKind::Internal,
            ),
            (
                InvoiceError::CorruptFailure {
                    payment_hash: hash,
                    source: NotFailedBack::Form("bad".to_string()),
                },
                ErrorKind::Internal,
            ),
            (
                InvoiceError::Mismatched {
                    payment_hash: hash,
                    recorded: PaymentHash([8; 32]),
                },
                ErrorKind::Internal,
            ),
            (
                InvoiceError::NotRunning {
                    payment_hash: hash,
                    source: NodeError::NotRunning,
                },
                ErrorKind::Transient,
            ),
            (
                InvoiceError::NotText { payment_hash: hash },
                ErrorKind::Internal,
            ),
            (
                InvoiceError::Payments {
                    payment_hash: hash,
                    source: NodeError::PersistenceFailed,
                },
                ErrorKind::Internal,
            ),
            (
                InvoiceError::Shutdown {
                    payment_hash: hash,
                    source: crate::cancelled(),
                },
                ErrorKind::Transient,
            ),
            (
                InvoiceError::Store(StoreError::Newer {
                    path: "/wallet/wallet.sqlite".to_string(),
                    found: 2,
                    known: 1,
                }),
                ErrorKind::Internal,
            ),
            (
                InvoiceError::Unrecorded { payment_hash: hash },
                ErrorKind::Internal,
            ),
        ];
        for (error, expected) in cases {
            assert_eq!(error.kind(), expected, "{error}");
        }
    }

    fn invoice_at(hash: PaymentHash, timestamp: SystemTime) -> Bolt11Invoice {
        let secp = Secp256k1::new();
        let key = SecretKey::from_slice(&[0x42; 32]).unwrap();
        InvoiceBuilder::new(Currency::Regtest)
            .description("batched".to_string())
            .payment_hash(hash)
            .payment_secret(PaymentSecret([8; 32]))
            .timestamp(timestamp)
            .expiry_time(Duration::from_secs(3_600))
            .min_final_cltv_expiry_delta(144)
            .build_signed(|digest| secp.sign_ecdsa_recoverable(digest, &key))
            .unwrap()
    }

    fn claimed_detail(
        id: ldk_node::lightning::ln::channelmanager::PaymentId,
        hash: PaymentHash,
    ) -> ldk_node::payment::PaymentDetails {
        use ldk_node::payment::{PaymentDetails, PaymentDirection, PaymentKind, PaymentStatus};
        PaymentDetails {
            id,
            kind: PaymentKind::Bolt11 {
                hash,
                preimage: None,
                secret: None,
                counterparty_skimmed_fee_msat: None,
            },
            amount_msat: Some(50_000_000),
            fee_paid_msat: None,
            direction: PaymentDirection::Inbound,
            status: PaymentStatus::Succeeded,
            latest_update_timestamp: 0,
        }
    }

    #[test]
    fn claim_in_progress_is_transient_and_never_expired() {
        let now = Duration::from_hours(500_000);
        let past_ts = UNIX_EPOCH + now - Duration::from_hours(10);
        let bolt11 = invoice_at(PaymentHash([1; 32]), past_ts);
        let err = state_of_with(
            &bolt11,
            || Ok(now),
            |_| Ok(InboundPaymentLookup::ClaimInProgress { payment_id: None }),
        )
        .unwrap_err();
        assert!(matches!(
            err,
            InvoiceError::ClaimInProgress { payment_hash } if payment_hash == bolt11.payment_hash()
        ));
        assert_eq!(err.kind(), ErrorKind::Transient);
    }

    #[test]
    fn batched_expiry_uses_inbound_payment_by_hash_for_each_due_invoice() {
        use ldk_node::lightning::ln::channelmanager::PaymentId;

        let (_dir, store) = store("batched-expiry");
        let now = Duration::from_hours(500_000);
        let past_ts = UNIX_EPOCH + now - Duration::from_hours(6);
        let future_ts = UNIX_EPOCH + now;

        let expired_a = PaymentHash([1; 32]);
        let expired_b = PaymentHash([2; 32]);
        let paid = PaymentHash([3; 32]);
        let in_progress = PaymentHash([4; 32]);
        let open_clock_back = PaymentHash([5; 32]);
        let missing = PaymentHash([6; 32]);

        for (hash, ts) in [
            (expired_a, past_ts),
            (expired_b, past_ts),
            (paid, past_ts),
            (in_progress, past_ts),
            (open_clock_back, future_ts),
        ] {
            record(&store, &invoice_at(hash, ts)).unwrap();
        }
        let open_deadline = invoice_at(open_clock_back, future_ts)
            .expires_at()
            .and_then(deadline)
            .unwrap();

        let paid_detail = claimed_detail(PaymentId([30; 32]), paid);
        let due = [
            expired_a,
            expired_b,
            paid,
            in_progress,
            open_clock_back,
            missing,
        ];
        let batch = expired_batch_with(
            &store,
            &due,
            || Some(now),
            |hash| {
                if *hash == paid {
                    Ok(InboundPaymentLookup::Claimed {
                        details: paid_detail.clone(),
                    })
                } else if *hash == in_progress {
                    Ok(InboundPaymentLookup::ClaimInProgress {
                        payment_id: Some(PaymentId([40; 32])),
                    })
                } else {
                    Ok(InboundPaymentLookup::None)
                }
            },
        );
        assert!(batch.error.is_none());
        assert_eq!(
            batch.outcomes,
            vec![
                (expired_a, Expiry::Expired),
                (expired_b, Expiry::Expired),
                (paid, Expiry::Ended),
                (in_progress, Expiry::Ended),
                (open_clock_back, Expiry::Open(open_deadline)),
                (missing, Expiry::Ended),
            ]
        );
    }

    #[test]
    fn batched_expiry_resolves_earlier_invoices_before_returning_a_later_error() {
        let (_dir, store) = store("batched-expiry-partial");
        let now = Duration::from_hours(500_000);
        let past_ts = UNIX_EPOCH + now - Duration::from_hours(6);

        let earlier = PaymentHash([1; 32]);
        let failing = PaymentHash([2; 32]);
        let trailing = PaymentHash([3; 32]);
        for hash in [earlier, failing, trailing] {
            record(&store, &invoice_at(hash, past_ts)).unwrap();
        }

        let batch = expired_batch_with(
            &store,
            &[earlier, failing, trailing],
            || Some(now),
            |hash| {
                if *hash == failing {
                    Err(NodeError::PersistenceFailed)
                } else {
                    Ok(InboundPaymentLookup::None)
                }
            },
        );
        assert_eq!(batch.outcomes, vec![(earlier, Expiry::Expired)]);
        let err = batch.error.unwrap();
        assert_eq!(err.payment_hashes, vec![failing, trailing]);
        assert!(matches!(
            err.source,
            RecordError::Payments(NodeError::PersistenceFailed)
        ));
    }

    #[test]
    fn signed_expires_at_matches_bolt11_expires_at() {
        let secp = Secp256k1::new();
        let key = SecretKey::from_slice(&[0x42; 32]).unwrap();
        let sign = |digest: &_| secp.sign_ecdsa_recoverable(digest, &key);
        let default_expiry = InvoiceBuilder::new(Currency::Regtest)
            .description("default".to_string())
            .payment_hash(PaymentHash([1; 32]))
            .payment_secret(PaymentSecret([8; 32]))
            .duration_since_epoch(Duration::from_secs(1_700_000_000))
            .min_final_cltv_expiry_delta(144)
            .build_signed(sign)
            .unwrap();
        let explicit_expiry = InvoiceBuilder::new(Currency::Regtest)
            .description("explicit".to_string())
            .payment_hash(PaymentHash([2; 32]))
            .payment_secret(PaymentSecret([8; 32]))
            .duration_since_epoch(Duration::from_secs(1_700_000_000))
            .expiry_time(Duration::from_mins(15))
            .min_final_cltv_expiry_delta(144)
            .build_signed(sign)
            .unwrap();
        let overflow_expiry = InvoiceBuilder::new(Currency::Regtest)
            .description("overflow".to_string())
            .payment_hash(PaymentHash([3; 32]))
            .payment_secret(PaymentSecret([8; 32]))
            .duration_since_epoch(Duration::from_secs(1_700_000_000))
            .expiry_time(Duration::from_secs(u64::MAX))
            .min_final_cltv_expiry_delta(144)
            .build_signed(sign)
            .unwrap();

        assert_eq!(overflow_expiry.expires_at(), None);
        for bolt11 in [default_expiry, explicit_expiry, overflow_expiry] {
            let signed = bolt11
                .to_string()
                .parse::<SignedRawBolt11Invoice>()
                .unwrap();
            assert_eq!(signed_expires_at(&signed), bolt11.expires_at());
        }
    }

    #[test]
    fn invoice_as_str_matches_stored_bolt11_text() {
        let bolt11 = invoice();
        let raw = bolt11.to_string();
        let from_new = Invoice::new(bolt11.clone(), InvoiceState::Open { failure: None });
        let from_raw = Invoice::from_raw(bolt11, raw.clone(), InvoiceState::Open { failure: None });
        assert_eq!(from_new.as_str(), raw);
        assert_eq!(from_raw.as_str(), raw);
        assert_eq!(from_new, from_raw);
    }

    #[test]
    fn a_forged_signature_with_a_valid_checksum_is_refused_and_skipped() {
        let (_dir, store) = store("forged-signature");
        let secp = Secp256k1::new();
        let signer_key = SecretKey::from_slice(&[0x42; 32]).unwrap();
        let other_key = SecretKey::from_slice(&[0x43; 32]).unwrap();
        let other_pubkey = other_key.public_key(&secp);

        let now = Duration::from_hours(500_000);
        let future_ts = UNIX_EPOCH + now;
        let forged_hash = PaymentHash([0xaa; 32]);
        let forged_raw = InvoiceBuilder::new(Currency::Regtest)
            .description("forged".to_string())
            .payment_hash(forged_hash)
            .payment_secret(PaymentSecret([8; 32]))
            .payee_pub_key(other_pubkey)
            .timestamp(future_ts)
            .expiry_time(Duration::from_hours(1))
            .min_final_cltv_expiry_delta(144)
            .build_raw()
            .unwrap()
            .sign::<_, ()>(|digest| Ok(secp.sign_ecdsa_recoverable(digest, &signer_key)))
            .unwrap()
            .to_string();

        assert!(forged_raw.parse::<SignedRawBolt11Invoice>().is_ok());
        assert!(forged_raw.parse::<Bolt11Invoice>().is_err());

        let valid_hash = PaymentHash([0xbb; 32]);
        let valid_invoice = invoice_at(valid_hash, future_ts);
        let valid_deadline = valid_invoice.expires_at().and_then(deadline).unwrap();
        store.add_invoice(forged_hash, &forged_raw).unwrap();
        record(&store, &valid_invoice).unwrap();

        assert!(matches!(
            recorded(&store, forged_hash),
            Err(InvoiceError::Corrupt { .. })
        ));

        change(&store, forged_hash, Change::FailedBack(OVERCHARGED)).unwrap();
        assert_eq!(
            store.invoice(forged_hash).unwrap().map(|row| row.failure),
            Some(None)
        );

        let open = open_deadlines_with(&store, now, |_| Ok(InboundPaymentLookup::None)).unwrap();
        assert_eq!(open, vec![(valid_hash, valid_deadline)]);

        let batch = expired_batch_with(
            &store,
            &[forged_hash],
            || Some(now + Duration::from_hours(2)),
            |_| Ok(InboundPaymentLookup::None),
        );
        assert!(batch.error.is_none());
        assert_eq!(batch.outcomes, vec![(forged_hash, Expiry::Ended)]);
    }

    #[test]
    fn open_deadlines_excludes_claimed_keeps_in_progress_and_surfaces_lookup_errors() {
        use ldk_node::lightning::ln::channelmanager::PaymentId;

        let (_dir, store) = store("open-deadlines-lookup");
        let now = Duration::from_hours(500_000);
        let future_ts = UNIX_EPOCH + now;

        let claimed_hash = PaymentHash([1; 32]);
        let in_progress_hash = PaymentHash([2; 32]);
        let open_hash = PaymentHash([3; 32]);
        for hash in [claimed_hash, in_progress_hash, open_hash] {
            record(&store, &invoice_at(hash, future_ts)).unwrap();
        }
        let expected_deadline = invoice_at(open_hash, future_ts)
            .expires_at()
            .and_then(deadline)
            .unwrap();
        let detail = claimed_detail(PaymentId([10; 32]), claimed_hash);

        let mut open = open_deadlines_with(&store, now, |hash| {
            if *hash == claimed_hash {
                Ok(InboundPaymentLookup::Claimed {
                    details: detail.clone(),
                })
            } else if *hash == in_progress_hash {
                Ok(InboundPaymentLookup::ClaimInProgress { payment_id: None })
            } else {
                Ok(InboundPaymentLookup::None)
            }
        })
        .unwrap();
        open.sort_by_key(|(hash, _)| hash.0);
        assert_eq!(
            open,
            vec![
                (in_progress_hash, expected_deadline),
                (open_hash, expected_deadline),
            ]
        );

        let err = open_deadlines_with(&store, now, |_| Err(NodeError::NotRunning)).unwrap_err();
        assert!(matches!(err, RecordError::Payments(NodeError::NotRunning)));
    }
}
