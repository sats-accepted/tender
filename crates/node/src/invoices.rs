//! Spec 01, Invoices and sends: the wallet's record of each invoice it makes, in the data dir,
//! and what an invoice is now.

use std::fs::{self, DirBuilder, File};
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::{SystemTime, SystemTimeError, UNIX_EPOCH};

use ldk_node::NodeError;
use ldk_node::lightning_invoice::{
    Bolt11Invoice, Bolt11InvoiceDescriptionRef, ParseOrSemanticError,
};
use ldk_node::lightning_types::payment::PaymentHash;
use tokio::task::JoinError;
use wallet_core::invoice::{InvoiceState, state};

use crate::receive::{Arrival, arrival, payments};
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
    pub bolt11: Bolt11Invoice,
    pub state: InvoiceState,
}

impl Invoice {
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
    let path = path(data_dir, invoice.payment_hash());
    let dir = data_dir.file(DIR);
    if !dir.exists() {
        DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
        File::open(data_dir.as_ref())?.sync_all()?;
    }
    let partial = path.with_extension(PARTIAL);
    let mut file = File::create(&partial)?;
    file.write_all(invoice.to_string().as_bytes())?;
    file.sync_all()?;
    fs::rename(&partial, &path)?;
    File::open(&dir)?.sync_all()
}

/// The invoice recorded at `path`, which must be the one for `payment_hash`.
fn recorded(path: &Path, payment_hash: PaymentHash) -> Result<Option<Bolt11Invoice>, InvoiceError> {
    let shown = || path.display().to_string();
    let text = match fs::read_to_string(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        read => read.map_err(|source| InvoiceError::Read {
            path: shown(),
            source,
        })?,
    };
    let invoice = Bolt11Invoice::from_str(text.trim()).map_err(|source| InvoiceError::Corrupt {
        path: shown(),
        source,
    })?;
    if invoice.payment_hash() == payment_hash {
        Ok(Some(invoice))
    } else {
        Err(InvoiceError::Mismatched {
            path: shown(),
            recorded: invoice.payment_hash(),
        })
    }
}

impl Wallet {
    /// The invoice for `payment_hash` the wallet made, as it is now; `None` if it made none.
    ///
    /// # Errors
    ///
    /// Its record cannot be read or is not an invoice, the node's payments cannot be read or
    /// record a claim with no amount, or the runtime shuts down.
    pub async fn invoice(
        &self,
        payment_hash: PaymentHash,
    ) -> Result<Option<Invoice>, InvoiceError> {
        let path = path(&self.data_dir, payment_hash);
        self.blocking(move |node| {
            let Some(bolt11) = recorded(&path, payment_hash)? else {
                return Ok(None);
            };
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
            let state = state(bolt11.expires_at(), now, paid);
            Ok(Some(Invoice { bolt11, state }))
        })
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
            Some(invoice)
        );
    }

    #[test]
    fn an_invoice_keeps_its_description_as_it_was_given() {
        let invoice = Invoice {
            bolt11: invoice(),
            state: InvoiceState::Open,
        };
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
}
