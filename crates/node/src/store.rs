//! Spec 01, The wallet's store: the wallet's own records, in a SQLite database in the data dir,
//! apart from LDK Node's persistence.

use std::fmt;
use std::fs::{self, OpenOptions, Permissions};
use std::io::{self, ErrorKind};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use ldk_node::lightning_types::payment::PaymentHash;
use rusqlite::{Connection, OptionalExtension, params};

use crate::NetworkDir;
use crate::pay::Reason;
use crate::wait::FailedBack;

/// The store's file, in the data dir.
pub(crate) const FILE: &str = "wallet.sqlite";

/// The statements that bring the schema from each version to the next; the schema's version
/// is how many have run.
const MIGRATIONS: [&str; 1] = ["
    CREATE TABLE invoices (
        payment_hash BLOB PRIMARY KEY NOT NULL CHECK (length(payment_hash) = 32),
        bolt11 TEXT NOT NULL,
        failure TEXT
    ) STRICT;
    CREATE TABLE sends (
        payment_hash BLOB PRIMARY KEY NOT NULL CHECK (length(payment_hash) = 32),
        failure TEXT NOT NULL
    ) STRICT;
"];

/// The schema version this wallet writes, as many as [`MIGRATIONS`] holds.
const KNOWN: u32 = 1;

const _: () = assert!(MIGRATIONS.len() == KNOWN as usize);

/// A schema newer than this wallet's.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Newer {
    found: u32,
}

/// The migrations a schema at version `found` still needs.
fn pending(found: u32) -> Result<&'static [&'static str], Newer> {
    usize::try_from(found)
        .ok()
        .and_then(|found| MIGRATIONS.get(found..))
        .ok_or(Newer { found })
}

/// A step in opening the store.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Opening {
    Connect,
    JournalMode,
    Synchronous,
    Version,
}

impl fmt::Display for Opening {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Connect => "connecting",
            Self::JournalMode => "setting write-ahead-log mode",
            Self::Synchronous => "setting synchronous FULL",
            Self::Version => "reading the schema version",
        })
    }
}

/// What the store was asked to do.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Operation {
    AddInvoice(PaymentHash),
    ForgetSendFailure(PaymentHash),
    ListInvoices,
    Migrate { from: u32, to: u32 },
    ReadInvoice(PaymentHash),
    ReadSendFailure(PaymentHash),
    SetInvoiceFailure(PaymentHash),
    SetSendFailure(PaymentHash),
}

impl fmt::Display for Operation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AddInvoice(payment_hash) => write!(f, "adding invoice {payment_hash}"),
            Self::ForgetSendFailure(payment_hash) => {
                write!(f, "forgetting why send {payment_hash} last failed")
            }
            Self::ListInvoices => f.write_str("listing the invoices"),
            Self::Migrate { from, to } => write!(f, "bringing schema {from} up to {to}"),
            Self::ReadInvoice(payment_hash) => write!(f, "reading invoice {payment_hash}"),
            Self::ReadSendFailure(payment_hash) => {
                write!(f, "reading why send {payment_hash} failed")
            }
            Self::SetInvoiceFailure(payment_hash) => {
                write!(
                    f,
                    "recording why a payment to invoice {payment_hash} failed"
                )
            }
            Self::SetSendFailure(payment_hash) => {
                write!(f, "recording why send {payment_hash} failed")
            }
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("making the wallet's store {path} readable by its owner only")]
    Mode {
        path: String,
        #[source]
        source: io::Error,
    },
    #[error("the wallet's store {path} has schema {found}, newer than this wallet's {known}")]
    Newer {
        path: String,
        found: u32,
        known: u32,
    },
    #[error("the wallet's store {path} is in journal mode {mode}, not write-ahead-log")]
    NotWal { path: String, mode: String },
    #[error("opening the wallet's store {path}: {step}")]
    Open {
        path: String,
        step: Opening,
        #[source]
        source: Box<rusqlite::Error>,
    },
    #[error("{operation} in the wallet's store {path}")]
    Query {
        path: String,
        operation: Operation,
        #[source]
        source: Box<rusqlite::Error>,
    },
}

/// Makes `path` its owner's alone, if it exists; `create` makes it so if it does not.
fn owners(path: &Path, create: bool) -> io::Result<()> {
    if create {
        OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)?;
    }
    match fs::set_permissions(path, Permissions::from_mode(0o600)) {
        Err(error) if !create && error.kind() == ErrorKind::NotFound => Ok(()),
        set => set,
    }
}

/// Creates `file` in `data_dir` if absent, and sets mode 0600 on it and any SQLite companion
/// files (`-wal`, `-shm`, `-journal`) before SQLite opens them; returns the failing path on error.
pub(crate) fn restrict_sqlite_files(
    data_dir: &NetworkDir,
    file: &str,
) -> Result<(), (PathBuf, io::Error)> {
    [(data_dir.file(file), true)]
        .into_iter()
        .chain(
            ["-wal", "-shm", "-journal"].map(|end| (data_dir.file(&format!("{file}{end}")), false)),
        )
        .try_for_each(|(path, create)| owners(&path, create).map_err(|source| (path, source)))
}

/// An invoice's row as stored: bytes, for the reader to decode.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct InvoiceRow {
    pub(crate) bolt11: Vec<u8>,
    pub(crate) failure: Option<Vec<u8>>,
}

fn read_invoice_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<InvoiceRow> {
    let bolt11 = row.get_ref(0)?.as_bytes()?.to_vec();
    let failure = row.get_ref(1)?.as_bytes_or_null()?.map(<[u8]>::to_vec);
    Ok(InvoiceRow { bolt11, failure })
}

/// What to write to an invoice row's `failure` column after reading it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum FailureUpdate {
    Keep,
    Set(Option<FailedBack>),
}

/// The wallet's store, open; its calls block.
pub(crate) struct Store {
    path: PathBuf,
    connection: Mutex<Connection>,
}

impl Store {
    /// Opens the store in `data_dir`, creating it if it is new, and brings its schema up to
    /// this wallet's; blocking.
    pub(crate) fn open(data_dir: &NetworkDir) -> Result<Self, StoreError> {
        let path = data_dir.file(FILE);
        let shown = path.display().to_string();
        // Before SQLite opens them: it gives a -wal or -shm it creates the database's mode,
        // and leaves one it finds as it is.
        restrict_sqlite_files(data_dir, FILE).map_err(|(failed, source)| StoreError::Mode {
            path: failed.display().to_string(),
            source,
        })?;
        let opened = |step| {
            let path = shown.clone();
            move |source| StoreError::Open {
                path,
                step,
                source: Box::new(source),
            }
        };
        let mut connection = Connection::open(&path).map_err(opened(Opening::Connect))?;
        let mode: String = connection
            .pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))
            .map_err(opened(Opening::JournalMode))?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(StoreError::NotWal { path: shown, mode });
        }
        // Durable once a commit returns, where NORMAL may lose the latest to a power loss.
        connection
            .pragma_update(None, "synchronous", "FULL")
            .map_err(opened(Opening::Synchronous))?;
        let found: u32 = connection
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .map_err(opened(Opening::Version))?;
        let pending = pending(found).map_err(|Newer { found }| StoreError::Newer {
            path: shown.clone(),
            found,
            known: KNOWN,
        })?;
        if !pending.is_empty() {
            let migrated = |source| StoreError::Query {
                path: shown.clone(),
                operation: Operation::Migrate {
                    from: found,
                    to: KNOWN,
                },
                source: Box::new(source),
            };
            let transaction = connection.transaction().map_err(migrated)?;
            pending
                .iter()
                .try_for_each(|migration| transaction.execute_batch(migration))
                .map_err(migrated)?;
            transaction
                .pragma_update(None, "user_version", KNOWN)
                .map_err(migrated)?;
            transaction.commit().map_err(migrated)?;
        }
        Ok(Self {
            path,
            connection: Mutex::new(connection),
        })
    }

    fn connection(&self) -> MutexGuard<'_, Connection> {
        // A panic mid-call leaves no transaction open: an unfinished one rolls back on drop.
        self.connection
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn query_error(&self, operation: Operation, source: rusqlite::Error) -> StoreError {
        StoreError::Query {
            path: self.path.display().to_string(),
            operation,
            source: Box::new(source),
        }
    }

    /// Runs `query` on the connection for `operation`.
    fn run<T>(
        &self,
        operation: Operation,
        query: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> Result<T, StoreError> {
        let connection = self.connection();
        query(&connection).map_err(|source| self.query_error(operation, source))
    }

    /// Records the invoice `bolt11` the wallet made for `payment_hash`; one already recorded
    /// for it is an error.
    pub(crate) fn add_invoice(
        &self,
        payment_hash: PaymentHash,
        bolt11: &str,
    ) -> Result<(), StoreError> {
        self.run(Operation::AddInvoice(payment_hash), |connection| {
            connection
                .execute(
                    "INSERT INTO invoices (payment_hash, bolt11) VALUES (?1, ?2)",
                    params![payment_hash.0, bolt11],
                )
                .map(drop)
        })
    }

    /// The BOLT11 text of the invoice for `payment_hash`, and the failure recorded with it.
    pub(crate) fn invoice(
        &self,
        payment_hash: PaymentHash,
    ) -> Result<Option<InvoiceRow>, StoreError> {
        self.run(Operation::ReadInvoice(payment_hash), |connection| {
            connection
                .query_row(
                    "SELECT bolt11, failure FROM invoices WHERE payment_hash = ?1",
                    params![payment_hash.0],
                    read_invoice_row,
                )
                .optional()
        })
    }

    /// Reads the invoice row for `payment_hash` and conditionally updates its `failure` under one
    /// connection lock.
    pub(crate) fn update_invoice_failure(
        &self,
        payment_hash: PaymentHash,
        decide: impl FnOnce(Option<InvoiceRow>) -> FailureUpdate,
    ) -> Result<(), StoreError> {
        let connection = self.connection();
        let row = connection
            .query_row(
                "SELECT bolt11, failure FROM invoices WHERE payment_hash = ?1",
                params![payment_hash.0],
                read_invoice_row,
            )
            .optional()
            .map_err(|source| self.query_error(Operation::ReadInvoice(payment_hash), source))?;
        let FailureUpdate::Set(failure) = decide(row) else {
            return Ok(());
        };
        let failure = failure.map(|failure| failure.to_string());
        connection
            .execute(
                "UPDATE invoices SET failure = ?2 WHERE payment_hash = ?1",
                params![payment_hash.0, failure],
            )
            .map(drop)
            .map_err(|source| self.query_error(Operation::SetInvoiceFailure(payment_hash), source))
    }

    /// Records `reason`, by its code, as why the latest attempt at the send for
    /// `payment_hash` failed.
    pub(crate) fn set_send_failure(
        &self,
        payment_hash: PaymentHash,
        reason: Reason,
    ) -> Result<(), StoreError> {
        let failure = reason.code();
        self.run(Operation::SetSendFailure(payment_hash), |connection| {
            connection
                .execute(
                    "INSERT INTO sends (payment_hash, failure) VALUES (?1, ?2)
                     ON CONFLICT (payment_hash) DO UPDATE SET failure = excluded.failure",
                    params![payment_hash.0, failure],
                )
                .map(drop)
        })
    }

    /// Why the latest attempt at the send for `payment_hash` failed, as stored: bytes, for
    /// the reader to decode.
    pub(crate) fn send_failure(
        &self,
        payment_hash: PaymentHash,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        self.run(Operation::ReadSendFailure(payment_hash), |connection| {
            connection
                .query_row(
                    "SELECT failure FROM sends WHERE payment_hash = ?1",
                    params![payment_hash.0],
                    |row| Ok(row.get_ref(0)?.as_bytes()?.to_vec()),
                )
                .optional()
        })
    }

    /// Forgets why the send for `payment_hash` last failed, if anything was recorded.
    pub(crate) fn forget_send_failure(&self, payment_hash: PaymentHash) -> Result<(), StoreError> {
        self.run(Operation::ForgetSendFailure(payment_hash), |connection| {
            connection
                .execute(
                    "DELETE FROM sends WHERE payment_hash = ?1",
                    params![payment_hash.0],
                )
                .map(drop)
        })
    }

    /// Runs `sql` as it is, for a test to write what the wallet never would.
    #[cfg(test)]
    pub(crate) fn execute(&self, sql: &str) {
        self.run(Operation::ListInvoices, |connection| {
            connection.execute_batch(sql)
        })
        .unwrap();
    }

    /// Inserts `rows` into `invoices` in one transaction; panics on error.
    #[cfg(test)]
    pub(crate) fn seed_invoices(&self, rows: &[(PaymentHash, String)]) {
        self.run(Operation::ListInvoices, |connection| {
            let tx = connection.unchecked_transaction()?;
            {
                let mut stmt =
                    tx.prepare("INSERT INTO invoices (payment_hash, bolt11) VALUES (?1, ?2)")?;
                rows.iter().try_for_each(|(hash, bolt11)| {
                    stmt.execute(params![hash.0, bolt11]).map(drop)
                })?;
            }
            tx.commit()
        })
        .unwrap();
    }

    /// Every invoice row the wallet made, keyed by its payment hash.
    pub(crate) fn all_invoices(&self) -> Result<Vec<(PaymentHash, InvoiceRow)>, StoreError> {
        self.run(Operation::ListInvoices, |connection| {
            connection
                .prepare("SELECT payment_hash, bolt11, failure FROM invoices")?
                .query_map([], |row| {
                    let hash = PaymentHash(row.get::<_, [u8; 32]>(0)?);
                    let bolt11 = row.get_ref(1)?.as_bytes()?.to_vec();
                    let failure = row.get_ref(2)?.as_bytes_or_null()?.map(<[u8]>::to_vec);
                    Ok((hash, InvoiceRow { bolt11, failure }))
                })?
                .collect()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::temp_data_dir::TempDataDir;

    const HASH: PaymentHash = PaymentHash([7; 32]);
    const OTHER: FailedBack = FailedBack::Refused(crate::wait::Refusal::Other);

    fn reason(code: &str) -> Reason {
        code.parse().unwrap()
    }

    /// A data dir as the lock leaves it, made.
    fn made(test: &str) -> TempDataDir {
        let dir = TempDataDir::new(test);
        fs::create_dir_all(dir.0.as_ref()).unwrap();
        dir
    }

    fn row(bolt11: &[u8], failure: Option<&[u8]>) -> InvoiceRow {
        InvoiceRow {
            bolt11: bolt11.to_vec(),
            failure: failure.map(<[u8]>::to_vec),
        }
    }

    #[test]
    fn a_new_schema_runs_every_migration_and_a_current_one_none() {
        assert_eq!(pending(0), Ok(&MIGRATIONS[..]));
        assert_eq!(pending(KNOWN), Ok(&[][..]));
    }

    #[test]
    fn a_schema_newer_than_the_wallets_is_refused() {
        assert_eq!(pending(KNOWN + 1), Err(Newer { found: KNOWN + 1 }));
    }

    #[test]
    fn a_store_opened_again_keeps_what_it_holds() {
        let dir = made("store-reopen");
        Store::open(&dir.0)
            .unwrap()
            .add_invoice(HASH, "lnbcrt1")
            .unwrap();
        let store = Store::open(&dir.0).unwrap();
        assert_eq!(store.invoice(HASH).unwrap(), Some(row(b"lnbcrt1", None)));
        assert_eq!(
            store.all_invoices().unwrap(),
            [(HASH, row(b"lnbcrt1", None))]
        );
    }

    #[test]
    fn an_invoice_already_recorded_is_not_recorded_again() {
        let dir = made("store-twice");
        let store = Store::open(&dir.0).unwrap();
        store.add_invoice(HASH, "lnbcrt1").unwrap();
        assert!(matches!(
            store.add_invoice(HASH, "lnbcrt2"),
            Err(StoreError::Query {
                operation: Operation::AddInvoice(HASH),
                ..
            })
        ));
    }

    #[test]
    fn a_store_and_its_log_are_their_owners_alone_even_if_they_were_not() {
        let dir = made("store-mode");
        let path = dir.0.file(FILE);
        let wal = dir.0.file("wallet.sqlite-wal");
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        drop(Store::open(&dir.0).unwrap());
        for path in [&path, &wal] {
            if !path.exists() {
                fs::write(path, "").unwrap();
            }
            fs::set_permissions(path, Permissions::from_mode(0o644)).unwrap();
        }
        let store = Store::open(&dir.0).unwrap();
        store.add_invoice(HASH, "lnbcrt1").unwrap();
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(&wal), 0o600);
    }

    #[test]
    fn a_failure_is_set_and_cleared_on_its_invoice() {
        let dir = made("store-failure");
        let store = Store::open(&dir.0).unwrap();
        store.add_invoice(HASH, "lnbcrt1").unwrap();
        store
            .update_invoice_failure(HASH, |found| {
                assert_eq!(found, Some(row(b"lnbcrt1", None)));
                FailureUpdate::Set(Some(OTHER))
            })
            .unwrap();
        assert_eq!(
            store.invoice(HASH).unwrap(),
            Some(row(b"lnbcrt1", Some(b"other")))
        );
        store
            .update_invoice_failure(HASH, |found| {
                assert_eq!(found, Some(row(b"lnbcrt1", Some(b"other"))));
                FailureUpdate::Keep
            })
            .unwrap();
        assert_eq!(
            store.invoice(HASH).unwrap(),
            Some(row(b"lnbcrt1", Some(b"other")))
        );
        store
            .update_invoice_failure(HASH, |_| FailureUpdate::Set(None))
            .unwrap();
        assert_eq!(store.invoice(HASH).unwrap(), Some(row(b"lnbcrt1", None)));
    }

    #[test]
    fn a_send_failure_is_replaced_by_the_next_and_forgotten() {
        let dir = made("store-send");
        let store = Store::open(&dir.0).unwrap();
        assert_eq!(store.send_failure(HASH).unwrap(), None);
        store
            .set_send_failure(HASH, reason("route_not_found"))
            .unwrap();
        store
            .set_send_failure(HASH, reason("recipient_rejected"))
            .unwrap();
        assert_eq!(
            store.send_failure(HASH).unwrap(),
            Some(b"recipient_rejected".to_vec())
        );
        store.forget_send_failure(HASH).unwrap();
        assert_eq!(store.send_failure(HASH).unwrap(), None);
        store.forget_send_failure(HASH).unwrap();
    }

    #[test]
    fn a_store_with_a_newer_schema_refuses_to_open() {
        let dir = made("store-newer");
        drop(Store::open(&dir.0).unwrap());
        let connection = Connection::open(dir.0.file(FILE)).unwrap();
        connection
            .pragma_update(None, "user_version", KNOWN + 1)
            .unwrap();
        drop(connection);
        assert!(matches!(
            Store::open(&dir.0),
            Err(StoreError::Newer {
                found: 2,
                known: 1,
                ..
            })
        ));
    }
}
