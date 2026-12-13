//! Spec 01, Invoices and sends: the wallet's record of each invoice it makes, in the wallet's
//! store, with why its latest payment was failed back, and what an invoice is now.

use std::str::FromStr;
use std::time::{Duration, SystemTime, SystemTimeError, UNIX_EPOCH};

use ldk_node::lightning_invoice::{
    Bolt11Invoice, Bolt11InvoiceDescriptionRef, ParseOrSemanticError,
};
use ldk_node::lightning_types::payment::PaymentHash;
use ldk_node::{Node, NodeError};
use tender_core::error::ErrorKind;
use tender_core::invoice::{InvoiceState as CoreState, Paid, deadline, state};
use tokio::task::JoinError;

use crate::Wallet;
use crate::receive::{Arrival, arrival, claimed, payments};
use crate::store::{InvoiceRow, Store, StoreError};
use crate::wait::{FailedBack, NotFailedBack};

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
fn state_of(node: &Node, bolt11: &Bolt11Invoice) -> Result<CoreState, InvoiceError> {
    let payment_hash = bolt11.payment_hash();
    let payments = payments(node).map_err(|source| match source {
        NodeError::NotRunning => InvoiceError::NotRunning {
            payment_hash,
            source,
        },
        source => InvoiceError::Payments {
            payment_hash,
            source,
        },
    })?;
    let paid = match arrival(&payments, payment_hash) {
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
    payment_hash: PaymentHash,
) -> Result<Option<Invoice>, InvoiceError> {
    let Some((bolt11, failure)) = recorded(store, payment_hash)? else {
        return Ok(None);
    };
    let state = InvoiceState::new(state_of(node, &bolt11)?, failure);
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

/// When the wallet's open invoices each end if unpaid, since the Unix epoch, at `now`;
/// blocking. A record that is not one is passed over, for a read of it to report.
pub(crate) fn open_deadlines(
    node: &Node,
    store: &Store,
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
    let claimed = claimed(&payments(node).map_err(RecordError::Payments)?);
    Ok(unended
        .into_iter()
        .filter(|(payment_hash, _)| !claimed.contains(payment_hash))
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

/// Whether the invoice for `payment_hash`, its deadline passed, ended unpaid; blocking.
pub(crate) fn expired(
    node: &Node,
    store: &Store,
    payment_hash: PaymentHash,
) -> Result<Expiry, RecordError> {
    match read(node, store, payment_hash) {
        Ok(Some(invoice)) => Ok(match invoice.state() {
            InvoiceState::Expired => Expiry::Expired,
            InvoiceState::Open { .. } => invoice
                .bolt11()
                .expires_at()
                .and_then(deadline)
                .map_or(Expiry::Ended, Expiry::Open),
            InvoiceState::Paid(_) => Expiry::Ended,
        }),
        Err(InvoiceError::NotRunning { source, .. } | InvoiceError::Payments { source, .. }) => {
            Err(RecordError::Payments(source))
        }
        Err(InvoiceError::Store(source)) => Err(RecordError::Store(source)),
        // Gone, not a record, or claimed with no amount: no end of its own to raise.
        Ok(None) | Err(_) => Ok(Expiry::Ended),
    }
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
}
