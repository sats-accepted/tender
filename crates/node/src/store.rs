//! Spec 01, The wallet's store: the wallet's own records, in a SQLite database in the data dir,
//! apart from LDK Node's persistence.

use std::fmt;
use std::fs::{self, OpenOptions, Permissions};
use std::io::{self, ErrorKind};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rusqlite::Connection;

use crate::NetworkDir;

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
    Migrate { from: u32, to: u32 },
}

impl fmt::Display for Operation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Migrate { from, to } => write!(f, "bringing schema {from} up to {to}"),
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

/// The wallet's store, open; its calls block.
pub(crate) struct Store {
    _connection: Mutex<Connection>,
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
            _connection: Mutex::new(connection),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::temp_data_dir::TempDataDir;

    /// A data dir as the lock leaves it, made.
    fn made(test: &str) -> TempDataDir {
        let dir = TempDataDir::new(test);
        fs::create_dir_all(dir.0.as_ref()).unwrap();
        dir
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
        let _store = Store::open(&dir.0).unwrap();
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(&wal), 0o600);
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
