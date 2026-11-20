//! Spec 01, Invoices and sends: the wallet's record of each invoice it makes, in the data dir,
//! with why its latest payment was failed back, and what an invoice is now.

use std::fs::{self, DirBuilder, File};
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::{Duration, SystemTime, SystemTimeError, UNIX_EPOCH};

use ldk_node::lightning_invoice::{
    Bolt11Invoice, Bolt11InvoiceDescriptionRef, ParseOrSemanticError,
};
use ldk_node::lightning_types::payment::PaymentHash;
use ldk_node::{Node, NodeError};
use tokio::task::JoinError;
use wallet_core::hex::bytes32;
use wallet_core::invoice::{InvoiceState, deadline, state};

use crate::receive::{Arrival, arrival, claimed, payments};
use crate::wait::{FailedBack, NotFailedBack};
use crate::{DataDir, Wallet};

/// The directory of the wallet's invoice records, in the data dir.
const DIR: &str = "invoices";

/// The extension of a record being written, renamed away once whole.
const PARTIAL: &str = "partial";

/// Removes what a crash left of records being written; blocking.
pub(crate) fn sweep(data_dir: &DataDir) -> io::Result<()> {
    let entries = match fs::read_dir(data_dir.file(DIR)) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        entries => entries?,
    };
    entries
        .map(|entry| entry.map(|entry| entry.path()))
        .filter(|path| {
            path.as_ref().map_or(true, |path| {
                path.extension().is_some_and(|ext| ext == PARTIAL)
            })
        })
        .try_for_each(|path| fs::remove_file(path?))
}

#[derive(Debug, thiserror::Error)]
pub enum InvoiceError {
    #[error("reading invoice {payment_hash}: the clock is before the Unix epoch")]
    Clock {
        payment_hash: PaymentHash,
        #[source]
        source: SystemTimeError,
    },
    #[error("the record {path} is not an invoice")]
    Corrupt {
        path: String,
        #[source]
        source: ParseOrSemanticError,
    },
    #[error("the record {path} holds no reason a payment was failed back on its second line")]
    CorruptFailure {
        path: String,
        #[source]
        source: NotFailedBack,
    },
    #[error("the record {path} holds invoice {recorded}, not the one its name says")]
    Mismatched { path: String, recorded: PaymentHash },
    #[error("reading the node's payments for invoice {payment_hash}")]
    Payments {
        payment_hash: PaymentHash,
        #[source]
        source: NodeError,
    },
    #[error("reading the record {path}")]
    Read {
        path: String,
        #[source]
        source: io::Error,
    },
    #[error("reading invoice {payment_hash}: the runtime shut down")]
    Shutdown {
        payment_hash: PaymentHash,
        #[source]
        source: JoinError,
    },
    #[error("invoice {payment_hash} was paid but the node recorded no amount for it")]
    Unrecorded { payment_hash: PaymentHash },
}

/// An invoice the wallet made, and its state when it was read.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Invoice {
    bolt11: Bolt11Invoice,
    state: InvoiceState,
    /// Why its latest payment was failed back, kept only while it is open.
    failure: Option<FailedBack>,
}

impl Invoice {
    /// The invoice `bolt11` in `state`, with the `recorded` failure only if it is still open.
    pub fn new(bolt11: Bolt11Invoice, state: InvoiceState, recorded: Option<FailedBack>) -> Self {
        let failure = recorded.filter(|_| state == InvoiceState::Open);
        Self {
            bolt11,
            state,
            failure,
        }
    }

    pub fn bolt11(&self) -> &Bolt11Invoice {
        &self.bolt11
    }

    pub fn state(&self) -> InvoiceState {
        self.state
    }

    /// Why its latest payment was failed back, while it is open.
    pub fn failure(&self) -> Option<FailedBack> {
        self.failure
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

/// Where the record of the invoice for `payment_hash` lives.
pub(crate) fn path(data_dir: &DataDir, payment_hash: PaymentHash) -> PathBuf {
    data_dir.file(DIR).join(payment_hash.to_string())
}

/// Writes the record of `invoice` so it survives a crash once this returns; blocking.
pub(crate) fn record(data_dir: &DataDir, invoice: &Bolt11Invoice) -> io::Result<()> {
    write(data_dir, invoice, None)
}

/// Writes the record of `invoice`, with `failure` on a second line, whole or not at all;
/// blocking.
fn write(
    data_dir: &DataDir,
    invoice: &Bolt11Invoice,
    failure: Option<FailedBack>,
) -> io::Result<()> {
    let path = path(data_dir, invoice.payment_hash());
    let dir = data_dir.file(DIR);
    if !dir.exists() {
        DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
        File::open(data_dir.as_ref())?.sync_all()?;
    }
    let text = match failure {
        None => invoice.to_string(),
        Some(failure) => format!("{invoice}\n{failure}"),
    };
    let partial = path.with_extension(PARTIAL);
    let mut file = File::create(&partial)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    fs::rename(&partial, &path)?;
    File::open(&dir)?.sync_all()
}

/// The invoice recorded at `path`, which must be the one for `payment_hash`, and the failure
/// recorded with it.
fn recorded(
    path: &Path,
    payment_hash: PaymentHash,
) -> Result<Option<(Bolt11Invoice, Option<FailedBack>)>, InvoiceError> {
    let shown = || path.display().to_string();
    let text = match fs::read_to_string(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        read => read.map_err(|source| InvoiceError::Read {
            path: shown(),
            source,
        })?,
    };
    let text = text.trim();
    let (invoice, failure) = match text.split_once('\n') {
        None => (text, None),
        Some((invoice, failure)) => (invoice, Some(failure)),
    };
    let invoice = Bolt11Invoice::from_str(invoice).map_err(|source| InvoiceError::Corrupt {
        path: shown(),
        source,
    })?;
    if invoice.payment_hash() != payment_hash {
        return Err(InvoiceError::Mismatched {
            path: shown(),
            recorded: invoice.payment_hash(),
        });
    }
    let failure =
        failure
            .map(str::parse)
            .transpose()
            .map_err(|source| InvoiceError::CorruptFailure {
                path: shown(),
                source,
            })?;
    Ok(Some((invoice, failure)))
}

/// The state now of the recorded invoice `bolt11`; blocking.
fn state_of(node: &Node, bolt11: &Bolt11Invoice) -> Result<InvoiceState, InvoiceError> {
    let payment_hash = bolt11.payment_hash();
    let payments = payments(node).map_err(|source| InvoiceError::Payments {
        payment_hash,
        source,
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
fn read(
    node: &Node,
    data_dir: &DataDir,
    payment_hash: PaymentHash,
) -> Result<Option<Invoice>, InvoiceError> {
    let Some((bolt11, failure)) = recorded(&path(data_dir, payment_hash), payment_hash)? else {
        return Ok(None);
    };
    let state = state_of(node, &bolt11)?;
    Ok(Some(Invoice::new(bolt11, state, failure)))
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

/// An invoice's record could not be read or written, so a change to it is not recorded.
#[derive(Debug, thiserror::Error)]
pub enum RecordError {
    #[error("listing the records in {path}")]
    List {
        path: String,
        #[source]
        source: io::Error,
    },
    #[error("reading the node's payments to tell which invoices are open")]
    Payments(#[source] NodeError),
    #[error("reading the record {path}")]
    Read {
        path: String,
        #[source]
        source: io::Error,
    },
    #[error("writing the record {path}")]
    Write {
        path: String,
        #[source]
        source: io::Error,
    },
}

/// Records `change` to the invoice for `payment_hash`, if the wallet made one; blocking. A
/// record that reads but is not one is left as it is, for a read of the invoice to report.
pub(crate) fn change(
    data_dir: &DataDir,
    payment_hash: PaymentHash,
    change: Change,
) -> Result<(), RecordError> {
    let path = path(data_dir, payment_hash);
    let (bolt11, recorded) = match recorded(&path, payment_hash) {
        Ok(Some(record)) => record,
        // One that will fail the same way on every replay.
        Err(error) if not_a_record(&error) => return Ok(()),
        Err(InvoiceError::Read { path, source }) => return Err(RecordError::Read { path, source }),
        Ok(None) | Err(_) => return Ok(()),
    };
    let failure = match rewrite(recorded, change) {
        Rewrite::Clear => None,
        Rewrite::Keep => return Ok(()),
        Rewrite::Record(reason) => Some(reason),
    };
    write(data_dir, &bolt11, failure).map_err(|source| RecordError::Write {
        path: path.display().to_string(),
        source,
    })
}

/// Whether `error`, reading a record's file, says it is not text or not a file.
fn not_text(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::InvalidData | ErrorKind::IsADirectory
    )
}

/// Whether `error`, from reading a record, says only that the record is not one, which every
/// later read finds the same.
fn not_a_record(error: &InvoiceError) -> bool {
    match error {
        InvoiceError::Read { source, .. } => not_text(source),
        InvoiceError::Corrupt { .. }
        | InvoiceError::CorruptFailure { .. }
        | InvoiceError::Mismatched { .. } => true,
        InvoiceError::Clock { .. }
        | InvoiceError::Payments { .. }
        | InvoiceError::Shutdown { .. }
        | InvoiceError::Unrecorded { .. } => false,
    }
}

/// When the wallet's open invoices each end if unpaid, since the Unix epoch, at `now`;
/// blocking. A record that is not one, or a file that is not a record, is passed over, for a
/// read of it to report.
pub(crate) fn open_deadlines(
    node: &Node,
    data_dir: &DataDir,
    now: Duration,
) -> Result<Vec<(PaymentHash, Duration)>, RecordError> {
    let dir = data_dir.file(DIR);
    let listed = |source| RecordError::List {
        path: dir.display().to_string(),
        source,
    };
    let entries = match fs::read_dir(&dir) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries.map_err(listed)?,
    };
    let names = entries
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<io::Result<Vec<_>>>()
        .map_err(listed)?;
    let mut bolt11s = Vec::new();
    for hash in names
        .iter()
        .filter_map(|name| name.to_str().and_then(bytes32).map(PaymentHash))
    {
        match recorded(&path(data_dir, hash), hash) {
            Ok(Some((bolt11, _))) => bolt11s.push(bolt11),
            Err(InvoiceError::Read { path, source }) if !not_text(&source) => {
                return Err(RecordError::Read { path, source });
            }
            // Gone since listed, or not a record, for a read of it to report.
            Ok(None) | Err(_) => {}
        }
    }
    // The cheap test first, as most records ended long ago.
    let unended: Vec<(Bolt11Invoice, Duration)> = bolt11s
        .into_iter()
        .filter_map(|bolt11| {
            let ends = bolt11.expires_at().and_then(deadline)?;
            (now <= ends).then_some((bolt11, ends))
        })
        .collect();
    if unended.is_empty() {
        return Ok(Vec::new());
    }
    let claimed = claimed(&payments(node).map_err(RecordError::Payments)?);
    Ok(unended
        .into_iter()
        .filter(|(bolt11, _)| !claimed.contains(&bolt11.payment_hash()))
        .map(|(bolt11, ends)| (bolt11.payment_hash(), ends))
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
    data_dir: &DataDir,
    payment_hash: PaymentHash,
) -> Result<Expiry, RecordError> {
    match read(node, data_dir, payment_hash) {
        Ok(Some(invoice)) => Ok(match invoice.state() {
            InvoiceState::Expired => Expiry::Expired,
            InvoiceState::Open => invoice
                .bolt11()
                .expires_at()
                .and_then(deadline)
                .map_or(Expiry::Ended, Expiry::Open),
            InvoiceState::Paid(_) => Expiry::Ended,
        }),
        Err(InvoiceError::Payments { source, .. }) => Err(RecordError::Payments(source)),
        Err(InvoiceError::Read { path, source }) if !not_text(&source) => {
            Err(RecordError::Read { path, source })
        }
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
        let data_dir = self.data_dir.clone();
        self.blocking(move |node| read(node, &data_dir, payment_hash))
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

    #[test]
    fn a_recorded_invoice_reads_back_as_it_was_made() {
        let dir = TempDataDir::new("recorded-invoice");
        let invoice = invoice();
        record(&dir.0, &invoice).unwrap();
        let path = path(&dir.0, invoice.payment_hash());
        assert_eq!(
            recorded(&path, invoice.payment_hash()).unwrap(),
            Some((invoice, None))
        );
    }

    #[test]
    fn an_invoice_keeps_its_description_as_it_was_given() {
        let invoice = Invoice::new(invoice(), InvoiceState::Open, None);
        assert_eq!(invoice.description(), "rent\nMay");
    }

    #[test]
    fn an_invoice_the_wallet_did_not_make_has_no_record() {
        let dir = TempDataDir::new("no-invoice");
        let path = path(&dir.0, PaymentHash([9; 32]));
        assert!(recorded(&path, PaymentHash([9; 32])).unwrap().is_none());
    }

    #[test]
    fn a_record_that_is_not_an_invoice_is_refused() {
        let dir = TempDataDir::new("corrupt-invoice");
        let path = path(&dir.0, PaymentHash([9; 32]));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "lnbcrt1nonsense").unwrap();
        assert!(matches!(
            recorded(&path, PaymentHash([9; 32])),
            Err(InvoiceError::Corrupt { .. })
        ));
    }

    #[test]
    fn a_record_of_another_invoice_than_its_name_says_is_refused() {
        let dir = TempDataDir::new("mismatched-invoice");
        let invoice = invoice();
        record(&dir.0, &invoice).unwrap();
        let other = path(&dir.0, PaymentHash([9; 32]));
        fs::rename(path(&dir.0, invoice.payment_hash()), &other).unwrap();
        assert!(matches!(
            recorded(&other, PaymentHash([9; 32])),
            Err(InvoiceError::Mismatched { .. })
        ));
    }

    #[test]
    fn what_a_crash_left_of_a_record_is_swept() {
        let dir = TempDataDir::new("partial-invoice");
        let invoice = invoice();
        record(&dir.0, &invoice).unwrap();
        let partial = path(&dir.0, PaymentHash([9; 32])).with_extension(PARTIAL);
        fs::write(&partial, "lnbcrt").unwrap();
        sweep(&dir.0).unwrap();
        assert!(!partial.exists());
        assert!(path(&dir.0, invoice.payment_hash()).exists());
    }

    const OVERCHARGED: FailedBack = FailedBack::Overcharged {
        withheld: wallet_core::amount::Msat(2_000_000),
        quoted: wallet_core::amount::Msat(1_000_000),
    };

    #[test]
    fn a_failure_recorded_with_an_invoice_reads_back_with_it() {
        let dir = TempDataDir::new("failed-invoice");
        let invoice = invoice();
        write(&dir.0, &invoice, Some(OVERCHARGED)).unwrap();
        let path = path(&dir.0, invoice.payment_hash());
        assert_eq!(
            recorded(&path, invoice.payment_hash()).unwrap(),
            Some((invoice, Some(OVERCHARGED)))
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
        let dir = TempDataDir::new("no-invoice-change");
        change(
            &dir.0,
            PaymentHash([9; 32]),
            Change::FailedBack(OVERCHARGED),
        )
        .unwrap();
        assert!(!path(&dir.0, PaymentHash([9; 32])).exists());
    }

    #[test]
    fn a_change_to_a_record_that_is_not_text_leaves_it_for_a_read_to_report() {
        let dir = TempDataDir::new("binary-change");
        let path = path(&dir.0, PaymentHash([9; 32]));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, [0xff, 0xfe]).unwrap();
        change(
            &dir.0,
            PaymentHash([9; 32]),
            Change::FailedBack(OVERCHARGED),
        )
        .unwrap();
        assert_eq!(fs::read(&path).unwrap(), [0xff, 0xfe]);
    }

    #[test]
    fn a_change_to_a_corrupt_record_leaves_it_for_a_read_to_report() {
        let dir = TempDataDir::new("corrupt-change");
        let path = path(&dir.0, PaymentHash([9; 32]));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "lnbcrt1nonsense").unwrap();
        change(
            &dir.0,
            PaymentHash([9; 32]),
            Change::FailedBack(OVERCHARGED),
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "lnbcrt1nonsense");
    }

    #[test]
    fn a_failure_shows_only_while_its_invoice_is_open() {
        let open = Invoice::new(invoice(), InvoiceState::Open, Some(OVERCHARGED));
        assert_eq!(open.failure(), Some(OVERCHARGED));
        let expired = Invoice::new(invoice(), InvoiceState::Expired, Some(OVERCHARGED));
        assert_eq!(expired.failure(), None);
    }

    #[test]
    fn a_record_whose_second_line_is_no_failure_is_refused() {
        let dir = TempDataDir::new("corrupt-failure");
        let invoice = invoice();
        let path = path(&dir.0, invoice.payment_hash());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, format!("{invoice}\nno_such_reason")).unwrap();
        assert!(matches!(
            recorded(&path, invoice.payment_hash()),
            Err(InvoiceError::CorruptFailure { .. })
        ));
    }
}
