//! Spec 01, Invoices and sends: the wallet's record of each invoice it makes, in the wallet's
//! store, with why its latest payment was failed back, and what an invoice is now.

use std::collections::HashMap;
use std::str::FromStr;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime, SystemTimeError, UNIX_EPOCH};

use ldk_node::lightning::ln::channelmanager::PaymentId;
use ldk_node::lightning_invoice::{
    Bolt11Invoice, Bolt11InvoiceDescriptionRef, ParseOrSemanticError,
};
use ldk_node::lightning_types::payment::PaymentHash;
use ldk_node::payment::PaymentDetails;
use ldk_node::{Node, NodeError};
use tender_core::error::ErrorKind;
use tender_core::invoice::{InvoiceState as CoreState, Paid, deadline, state};
use tokio::task::JoinError;

use crate::Wallet;
use crate::receive::{Arrival, claimed_ids, find_arrival, payments, probe_arrival};
use crate::store::{InvoiceRow, Store, StoreError};
use crate::wait::{FailedBack, NotFailedBack};

/// Non-authoritative `PaymentHash -> PaymentId` cache; misses fall back to LDK Node's store.
#[derive(Default)]
pub(crate) struct PaymentIds(Mutex<HashMap<PaymentHash, PaymentId>>);

impl PaymentIds {
    pub(crate) fn get(&self, hash: PaymentHash) -> Option<PaymentId> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&hash)
            .copied()
    }

    pub(crate) fn insert(&self, hash: PaymentHash, id: PaymentId) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(hash, id);
    }

    pub(crate) fn extend(&self, entries: impl IntoIterator<Item = (PaymentHash, PaymentId)>) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(entries);
    }
}

#[derive(Debug, thiserror::Error)]
pub enum InvoiceError {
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
            Self::Clock { .. }
            | Self::Corrupt { .. }
            | Self::CorruptFailure { .. }
            | Self::Mismatched { .. }
            | Self::NotText { .. }
            | Self::Payments { .. }
            | Self::Store(_)
            | Self::Unrecorded { .. } => ErrorKind::Internal,
            Self::NotRunning { .. } | Self::Shutdown { .. } => ErrorKind::Transient,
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
    state: InvoiceState,
}

impl Invoice {
    pub fn new(bolt11: Bolt11Invoice, state: InvoiceState) -> Self {
        Self { bolt11, state }
    }

    pub fn bolt11(&self) -> &Bolt11Invoice {
        &self.bolt11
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

/// The invoice recorded for `payment_hash`, and the failure recorded with it; blocking.
fn recorded(
    store: &Store,
    payment_hash: PaymentHash,
) -> Result<Option<(Bolt11Invoice, Option<FailedBack>)>, InvoiceError> {
    let Some(InvoiceRow { bolt11, failure }) =
        store.invoice(payment_hash).map_err(InvoiceError::Store)?
    else {
        return Ok(None);
    };
    let text = |bytes: Vec<u8>| {
        String::from_utf8(bytes).map_err(|_| InvoiceError::NotText { payment_hash })
    };
    let (bolt11, failure) = (text(bolt11)?, failure.map(text).transpose()?);
    let invoice = Bolt11Invoice::from_str(&bolt11).map_err(|source| InvoiceError::Corrupt {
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
    Ok(Some((invoice, failure)))
}

/// The state now of the recorded invoice `bolt11`; blocking.
fn state_of(
    node: &Node,
    bolt11: &Bolt11Invoice,
    payment_ids: &PaymentIds,
) -> Result<CoreState, InvoiceError> {
    let payment_hash = bolt11.payment_hash();
    let arrived = find_arrival(node, payment_hash, payment_ids).map_err(|source| match source {
        NodeError::NotRunning => InvoiceError::NotRunning {
            payment_hash,
            source,
        },
        source => InvoiceError::Payments {
            payment_hash,
            source,
        },
    })?;
    let paid = match arrived {
        None => None,
        Some(Arrival::Claimed(paid)) => Some(paid),
        Some(Arrival::Unrecorded) => return Err(InvoiceError::Unrecorded { payment_hash }),
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|source| InvoiceError::Clock {
            payment_hash,
            source,
        })?;
    Ok(state(bolt11.expires_at(), now, paid))
}

/// The invoice for `payment_hash` the wallet made, as it is now; blocking.
pub(crate) fn read(
    node: &Node,
    store: &Store,
    payment_ids: &PaymentIds,
    payment_hash: PaymentHash,
) -> Result<Option<Invoice>, InvoiceError> {
    let Some((bolt11, failure)) = recorded(store, payment_hash)? else {
        return Ok(None);
    };
    let state = InvoiceState::new(state_of(node, &bolt11, payment_ids)?, failure);
    Ok(Some(Invoice::new(bolt11, state)))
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
    let recorded = match recorded(store, payment_hash) {
        Ok(Some((_, recorded))) => recorded,
        Err(InvoiceError::Store(source)) => return Err(RecordError::Store(source)),
        // None made, or one that will fail the same way on every replay.
        Ok(None) | Err(_) => return Ok(()),
    };
    let failure = match rewrite(recorded, change) {
        Rewrite::Clear => None,
        Rewrite::Keep => return Ok(()),
        Rewrite::Record(reason) => Some(reason),
    };
    store
        .set_invoice_failure(payment_hash, failure)
        .map_err(RecordError::Store)
}

/// Deadlines of open invoices since the Unix epoch at `now`, seeding `payment_ids` from any
/// payment scan; blocking. Corrupt or missing records are passed over for a read to report.
pub(crate) fn open_deadlines(
    node: &Node,
    store: &Store,
    payment_ids: &PaymentIds,
    now: Duration,
) -> Result<Vec<(PaymentHash, Duration)>, RecordError> {
    let mut recorded_invoices = Vec::new();
    for payment_hash in store.invoices().map_err(RecordError::Store)? {
        match recorded(store, payment_hash) {
            Ok(Some((bolt11, _))) => recorded_invoices.push(bolt11),
            Err(InvoiceError::Store(source)) => return Err(RecordError::Store(source)),
            // Gone since listed, or not a record, for a read of it to report.
            Ok(None) | Err(_) => {}
        }
    }
    // The cheap test first, as most invoices ended long ago.
    let unended: Vec<(PaymentHash, Duration)> = recorded_invoices
        .into_iter()
        .filter_map(|bolt11| {
            let ends = bolt11.expires_at().and_then(deadline)?;
            (now <= ends).then_some((bolt11.payment_hash(), ends))
        })
        .collect();
    if unended.is_empty() {
        return Ok(Vec::new());
    }
    let claimed = claimed_ids(&payments(node).map_err(RecordError::Payments)?);
    payment_ids.extend(claimed.iter().map(|(&hash, &id)| (hash, id)));
    Ok(unended
        .into_iter()
        .filter(|(payment_hash, _)| !claimed.contains_key(payment_hash))
        .collect())
}

/// What a check of an invoice past its deadline found.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Expiry {
    /// Paid, or not an invoice the wallet can read: no end to raise, and nothing to watch.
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

enum PendingExpiry {
    Resolved(Expiry),
    Unresolved(Option<Duration>),
}

fn resolve_pending(
    pending: Vec<(PaymentHash, PendingExpiry)>,
    scan: &Result<HashMap<PaymentHash, PaymentId>, RecordError>,
    now: Option<Duration>,
) -> (Vec<(PaymentHash, Expiry)>, Vec<PaymentHash>) {
    let mut outcomes = Vec::with_capacity(pending.len());
    let mut unresolved = Vec::new();
    for (payment_hash, entry) in pending {
        match entry {
            PendingExpiry::Resolved(outcome) => outcomes.push((payment_hash, outcome)),
            PendingExpiry::Unresolved(expires_at) => match scan {
                Ok(claimed) => {
                    let outcome = if claimed.contains_key(&payment_hash) {
                        Expiry::Ended
                    } else if let Some(now) = now {
                        match state(expires_at, now, None) {
                            CoreState::Expired => Expiry::Expired,
                            CoreState::Open => expires_at
                                .and_then(deadline)
                                .map_or(Expiry::Ended, Expiry::Open),
                            CoreState::Paid(_) => Expiry::Ended,
                        }
                    } else {
                        Expiry::Ended
                    };
                    outcomes.push((payment_hash, outcome));
                }
                Err(_) => unresolved.push(payment_hash),
            },
        }
    }
    (outcomes, unresolved)
}

fn expired_batch_with(
    store: &Store,
    payment_ids: &PaymentIds,
    due: &[PaymentHash],
    now: impl FnOnce() -> Option<Duration>,
    mut get_payment: impl FnMut(&PaymentId) -> Result<Option<PaymentDetails>, NodeError>,
    all_payments: impl FnOnce() -> Result<Vec<PaymentDetails>, NodeError>,
) -> BatchExpiry {
    if due.is_empty() {
        return BatchExpiry {
            outcomes: Vec::new(),
            error: None,
        };
    }
    let mut pending = Vec::with_capacity(due.len());
    let mut has_unresolved = false;
    let mut early_error = None;
    let mut remaining = due.iter().copied();
    while let Some(payment_hash) = remaining.next() {
        let entry = match recorded(store, payment_hash) {
            Ok(Some((bolt11, _))) => {
                let cached = payment_ids.get(payment_hash);
                match probe_arrival(payment_hash, cached, &mut get_payment) {
                    Ok(Some((_, id))) => {
                        if cached != Some(id) {
                            payment_ids.insert(payment_hash, id);
                        }
                        PendingExpiry::Resolved(Expiry::Ended)
                    }
                    Ok(None) => {
                        has_unresolved = true;
                        PendingExpiry::Unresolved(bolt11.expires_at())
                    }
                    Err(source) => {
                        let hashes = std::iter::once(payment_hash).chain(remaining).collect();
                        early_error = Some((hashes, RecordError::Payments(source)));
                        break;
                    }
                }
            }
            Err(InvoiceError::Store(source)) => {
                let hashes = std::iter::once(payment_hash).chain(remaining).collect();
                early_error = Some((hashes, RecordError::Store(source)));
                break;
            }
            // Gone or not a record: no end of its own to raise.
            Ok(None) | Err(_) => PendingExpiry::Resolved(Expiry::Ended),
        };
        pending.push((payment_hash, entry));
    }
    let scan = if has_unresolved {
        match all_payments() {
            Ok(loaded) => {
                let claimed = claimed_ids(&loaded);
                payment_ids.extend(claimed.iter().map(|(&hash, &id)| (hash, id)));
                Ok(claimed)
            }
            Err(source) => Err(RecordError::Payments(source)),
        }
    } else {
        Ok(HashMap::new())
    };
    let now = (has_unresolved && scan.is_ok()).then(now).flatten();
    let (outcomes, mut unresolved_hashes) = resolve_pending(pending, &scan, now);
    let error = match (early_error, scan) {
        (Some((payment_hashes, source)), Ok(_)) => Some(ExpiryBatchError {
            payment_hashes,
            source,
        }),
        (Some((mut rest, source)), Err(_)) => {
            unresolved_hashes.append(&mut rest);
            Some(ExpiryBatchError {
                payment_hashes: unresolved_hashes,
                source,
            })
        }
        (None, Err(source)) => Some(ExpiryBatchError {
            payment_hashes: unresolved_hashes,
            source,
        }),
        (None, Ok(_)) => None,
    };
    BatchExpiry { outcomes, error }
}

/// Checks each invoice in `due` against one shared claimed-payment pass; blocking.
pub(crate) fn expired_batch(
    node: &Node,
    store: &Store,
    payment_ids: &PaymentIds,
    due: &[PaymentHash],
) -> BatchExpiry {
    expired_batch_with(
        store,
        payment_ids,
        due,
        || SystemTime::now().duration_since(UNIX_EPOCH).ok(),
        |id| node.payment(id),
        || payments(node),
    )
}

impl Wallet {
    /// The invoice for `payment_hash` the wallet made, as it is now; `None` if it made none.
    ///
    /// # Errors
    ///
    /// Its record cannot be read or is not an invoice and a failure, the node's payments cannot
    /// be read or record a claim with no amount, or the runtime shuts down.
    pub async fn invoice(
        &self,
        payment_hash: PaymentHash,
    ) -> Result<Option<Invoice>, InvoiceError> {
        let store = self.store.clone();
        let payment_ids = self.payment_ids.clone();
        self.blocking(move |node| read(node, &store, &payment_ids, payment_hash))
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
        record(&store, &invoice).unwrap();
        assert_eq!(
            recorded(&store, invoice.payment_hash()).unwrap(),
            Some((invoice, None))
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
        store
            .add_invoice(PaymentHash([9; 32]), &invoice().to_string())
            .unwrap();
        assert!(matches!(
            recorded(&store, PaymentHash([9; 32])),
            Err(InvoiceError::Mismatched { .. })
        ));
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
        assert_eq!(
            recorded(&store, invoice.payment_hash()).unwrap(),
            Some((invoice.clone(), Some(OVERCHARGED)))
        );
        change(&store, invoice.payment_hash(), Change::Received).unwrap();
        assert_eq!(
            recorded(&store, invoice.payment_hash()).unwrap(),
            Some((invoice, None))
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
        assert_eq!(store.invoices().unwrap(), Vec::<PaymentHash>::new());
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

    fn claimed_detail(id: PaymentId, hash: PaymentHash) -> PaymentDetails {
        use ldk_node::payment::{PaymentDirection, PaymentKind, PaymentStatus};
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
    fn batched_expiry_scans_payments_once_for_multiple_due_invoices() {
        let (_dir, store) = store("batched-expiry");
        let now = Duration::from_hours(500_000);
        let past_ts = UNIX_EPOCH + now - Duration::from_hours(6);
        let future_ts = UNIX_EPOCH + now;

        let expired_a = PaymentHash([1; 32]);
        let expired_b = PaymentHash([2; 32]);
        let paid_cached = PaymentHash([3; 32]);
        let paid_uncached = PaymentHash([4; 32]);
        let open_clock_back = PaymentHash([5; 32]);
        let missing = PaymentHash([6; 32]);

        for (hash, ts) in [
            (expired_a, past_ts),
            (expired_b, past_ts),
            (paid_cached, past_ts),
            (paid_uncached, past_ts),
            (open_clock_back, future_ts),
        ] {
            record(&store, &invoice_at(hash, ts)).unwrap();
        }
        let open_deadline = invoice_at(open_clock_back, future_ts)
            .expires_at()
            .and_then(deadline)
            .unwrap();

        let cached_id = PaymentId([30; 32]);
        let uncached_id = PaymentId([40; 32]);
        let payment_ids = PaymentIds::default();
        payment_ids.insert(paid_cached, cached_id);

        let cached_detail = claimed_detail(cached_id, paid_cached);
        let uncached_detail = claimed_detail(uncached_id, paid_uncached);

        let mut scan_calls = 0_usize;
        let due = [
            expired_a,
            expired_b,
            paid_cached,
            paid_uncached,
            open_clock_back,
            missing,
        ];
        let batch = expired_batch_with(
            &store,
            &payment_ids,
            &due,
            || Some(now),
            |id| Ok((*id == cached_id).then(|| cached_detail.clone())),
            || {
                scan_calls += 1;
                Ok(vec![uncached_detail.clone()])
            },
        );
        assert!(batch.error.is_none());

        assert_eq!(scan_calls, 1);
        assert_eq!(payment_ids.get(paid_uncached), Some(uncached_id));
        assert_eq!(
            batch.outcomes,
            vec![
                (expired_a, Expiry::Expired),
                (expired_b, Expiry::Expired),
                (paid_cached, Expiry::Ended),
                (paid_uncached, Expiry::Ended),
                (open_clock_back, Expiry::Open(open_deadline)),
                (missing, Expiry::Ended),
            ]
        );

        let mut scan_calls = 0_usize;
        let cached_only = expired_batch_with(
            &store,
            &payment_ids,
            &[paid_cached, paid_uncached],
            || Some(now),
            |id| {
                Ok(if *id == cached_id {
                    Some(cached_detail.clone())
                } else if *id == uncached_id {
                    Some(uncached_detail.clone())
                } else {
                    None
                })
            },
            || {
                scan_calls += 1;
                Ok(Vec::new())
            },
        );
        assert!(cached_only.error.is_none());
        assert_eq!(scan_calls, 0);
        assert_eq!(
            cached_only.outcomes,
            vec![(paid_cached, Expiry::Ended), (paid_uncached, Expiry::Ended)]
        );
    }
    #[test]
    fn batched_expiry_names_every_unresolved_hash_when_shared_scan_fails() {
        let (_dir, store) = store("batched-expiry-scan-err");
        let now = Duration::from_hours(500_000);
        let past_ts = UNIX_EPOCH + now - Duration::from_hours(6);

        let paid_cached = PaymentHash([1; 32]);
        let unresolved_a = PaymentHash([2; 32]);
        let unresolved_b = PaymentHash([3; 32]);
        for hash in [paid_cached, unresolved_a, unresolved_b] {
            record(&store, &invoice_at(hash, past_ts)).unwrap();
        }
        let cached_id = PaymentId([10; 32]);
        let payment_ids = PaymentIds::default();
        payment_ids.insert(paid_cached, cached_id);
        let cached_detail = claimed_detail(cached_id, paid_cached);

        let batch = expired_batch_with(
            &store,
            &payment_ids,
            &[paid_cached, unresolved_a, unresolved_b],
            || Some(now),
            |id| Ok((*id == cached_id).then(|| cached_detail.clone())),
            || Err(NodeError::NotRunning),
        );
        assert_eq!(batch.outcomes, vec![(paid_cached, Expiry::Ended)]);
        let err = batch.error.unwrap();
        assert_eq!(err.payment_hashes, vec![unresolved_a, unresolved_b]);
        assert!(matches!(
            err.source,
            RecordError::Payments(NodeError::NotRunning)
        ));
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
        let payment_ids = PaymentIds::default();

        let batch = expired_batch_with(
            &store,
            &payment_ids,
            &[earlier, failing, trailing],
            || Some(now),
            |id| {
                if *id == PaymentId(failing.0) {
                    Err(NodeError::PersistenceFailed)
                } else {
                    Ok(None)
                }
            },
            || Ok(Vec::new()),
        );
        assert_eq!(batch.outcomes, vec![(earlier, Expiry::Expired)]);
        let err = batch.error.unwrap();
        assert_eq!(err.payment_hashes, vec![failing, trailing]);
        assert!(matches!(
            err.source,
            RecordError::Payments(NodeError::PersistenceFailed)
        ));

        let both_failed = expired_batch_with(
            &store,
            &payment_ids,
            &[earlier, failing, trailing],
            || Some(now),
            |id| {
                if *id == PaymentId(failing.0) {
                    Err(NodeError::PersistenceFailed)
                } else {
                    Ok(None)
                }
            },
            || Err(NodeError::NotRunning),
        );
        assert_eq!(both_failed.outcomes, Vec::new());
        let err = both_failed.error.unwrap();
        assert_eq!(err.payment_hashes, vec![earlier, failing, trailing]);
        assert!(matches!(
            err.source,
            RecordError::Payments(NodeError::PersistenceFailed)
        ));
    }
}
