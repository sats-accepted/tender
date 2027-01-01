// This file is Copyright its original authors, visible in version control history.
//
// This file is licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. You may not use this file except in
// accordance with one or both of these licenses.

//! Objects related to [`SqliteStore`] live here.
use std::fmt;
#[cfg(test)]
use std::fs;
#[cfg(unix)]
use std::fs::OpenOptions;
use std::future::Future;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::panic::{RefUnwindSafe, UnwindSafe};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;

use lightning::io;
use lightning::util::persist::{
    KVStore, MigratableKVStore, PageToken, PaginatedKVStore, PaginatedListResponse,
};
use lightning_types::string::PrintableString;
use sqlite_thin::{named_params, Connection, DatabaseName, TransactionBehavior};
use tokio::sync::{mpsc, oneshot};

use crate::io::utils::{check_namespace_key_validity, create_dir_all_private};
use crate::io::{validate_batch_ops, BatchKVStore, BatchOp};
use crate::logger::{log_debug, log_error, LdkLogger, Logger};

mod migrations;

/// LDK Node's database file name.
pub const SQLITE_DB_FILE_NAME: &str = "ldk_node_data.sqlite";
/// LDK Node's table in which we store all data.
pub const KV_TABLE_NAME: &str = "ldk_node_data";

/// The default database file name.
pub const DEFAULT_SQLITE_DB_FILE_NAME: &str = "ldk_data.sqlite";

/// The default table in which we store all data.
pub const DEFAULT_KV_TABLE_NAME: &str = "ldk_data";

// The current SQLite `user_version`, which we can use if we'd ever need to do a schema migration.
const SCHEMA_USER_VERSION: u16 = 3;

// The number of entries returned per page in paginated list operations.
const PAGE_SIZE: usize = 50;

const REQUESTED_JOURNAL_MODE: &str = "wal";
const REQUESTED_SYNCHRONOUS_NAME: &str = "FULL";
// External numeric value returned by `PRAGMA synchronous` for FULL (SQLite pragma docs).
const REQUESTED_SYNCHRONOUS_CODE: i64 = 2;

/// Error returned inside [`io::Error`] when SQLite does not adopt the durability pragmas
/// [`SqliteStore`] requires.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DurabilityModeError {
    /// SQLite kept a different `journal_mode` than requested (for example on a filesystem
    /// without shared-memory support).
    JournalModeMismatch {
        /// The `journal_mode` requested by [`SqliteStore`].
        requested: &'static str,
        /// The effective `journal_mode` reported by SQLite.
        effective: String,
    },
    /// SQLite kept a different `synchronous` level than requested.
    SynchronousMismatch {
        /// The `synchronous` level name requested by [`SqliteStore`].
        requested: &'static str,
        /// The numeric `PRAGMA synchronous` code requested by [`SqliteStore`].
        requested_code: i64,
        /// The effective numeric `PRAGMA synchronous` code reported by SQLite.
        effective_code: i64,
    },
}

impl fmt::Display for DurabilityModeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::JournalModeMismatch {
                requested,
                effective,
            } => write!(
                f,
                "SQLite journal_mode mismatch: requested \"{}\", effective \"{}\"",
                requested, effective
            ),
            Self::SynchronousMismatch {
                requested,
                requested_code,
                effective_code,
            } => write!(
                f,
                "SQLite synchronous mismatch: requested {} ({}), effective {} ({})",
                requested,
                requested_code,
                synchronous_level_name(*effective_code),
                effective_code
            ),
        }
    }
}

impl std::error::Error for DurabilityModeError {}

pub(crate) fn synchronous_level_name(code: i64) -> &'static str {
    match code {
        0 => "OFF",
        1 => "NORMAL",
        2 => "FULL",
        3 => "EXTRA",
        _ => "UNKNOWN",
    }
}

fn verify_journal_mode(effective: String) -> Result<(), DurabilityModeError> {
    if effective.eq_ignore_ascii_case(REQUESTED_JOURNAL_MODE) {
        Ok(())
    } else {
        Err(DurabilityModeError::JournalModeMismatch {
            requested: REQUESTED_JOURNAL_MODE,
            effective,
        })
    }
}

fn verify_synchronous_code(effective_code: i64) -> Result<(), DurabilityModeError> {
    if effective_code == REQUESTED_SYNCHRONOUS_CODE {
        Ok(())
    } else {
        Err(DurabilityModeError::SynchronousMismatch {
            requested: REQUESTED_SYNCHRONOUS_NAME,
            requested_code: REQUESTED_SYNCHRONOUS_CODE,
            effective_code,
        })
    }
}

fn configure_durability(connection: &Connection) -> io::Result<()> {
    let effective_journal_mode: String = connection
        .pragma_update_and_check(
            Some(DatabaseName::Main),
            "journal_mode",
            REQUESTED_JOURNAL_MODE,
            |row| row.get(0),
        )
        .map_err(|e| {
            let msg = format!(
                "Failed to set PRAGMA journal_mode={}: {}",
                REQUESTED_JOURNAL_MODE, e
            );
            io::Error::new(io::ErrorKind::Other, msg)
        })?;
    verify_journal_mode(effective_journal_mode)
        .map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;

    // Explicit FULL overrides builds compiled with SQLITE_DEFAULT_WAL_SYNCHRONOUS=1 (NORMAL).
    let main = Some(DatabaseName::Main);
    connection
        .pragma_update(main, "synchronous", REQUESTED_SYNCHRONOUS_NAME)
        .map_err(|e| {
            let msg = format!(
                "Failed to set PRAGMA synchronous={}: {}",
                REQUESTED_SYNCHRONOUS_NAME, e
            );
            io::Error::new(io::ErrorKind::Other, msg)
        })?;
    let effective_synchronous: i64 = connection
        .pragma_query_value(Some(DatabaseName::Main), "synchronous", |row| row.get(0))
        .map_err(|e| {
            let msg = format!("Failed to read PRAGMA synchronous: {}", e);
            io::Error::new(io::ErrorKind::Other, msg)
        })?;
    verify_synchronous_code(effective_synchronous)
        .map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;

    Ok(())
}

/// A [`KVStore`] implementation that writes to and reads from an [SQLite] database.
///
/// Operations are enqueued synchronously in call order onto a single `"ldk-node-sqlite"` worker
/// thread that owns the SQLite connection. Dropping the store discards pending lazy removals,
/// drains every already-submitted non-lazy operation, and closes the connection (checkpointing
/// the WAL) before returning.
///
/// [SQLite]: https://sqlite.org
pub struct SqliteStore {
    sender: Option<mpsc::UnboundedSender<Command>>,
    worker: Option<thread::JoinHandle<()>>,
    is_closed: Arc<AtomicBool>,
    data_dir: PathBuf,
    logger: Arc<Mutex<Arc<Logger>>>,
    #[cfg(test)]
    keep_dir_on_drop: AtomicBool,
}

impl SqliteStore {
    /// Constructs a new [`SqliteStore`].
    ///
    /// If not already existing, a new SQLite database will be created in the given `data_dir` under the
    /// given `db_file_name` (or the default to [`DEFAULT_SQLITE_DB_FILE_NAME`] if set to `None`).
    ///
    /// SQLite's `:memory:` database name and `file:` URI filenames are not supported.
    ///
    /// Configures `journal_mode=WAL` and `synchronous=FULL` on the connection and refuses to open
    /// (returning an [`io::Error`] wrapping [`DurabilityModeError`]) if SQLite reports different
    /// effective settings.
    ///
    /// Similarly, the given `kv_table_name` will be used or default to [`DEFAULT_KV_TABLE_NAME`].
    pub fn new(
        data_dir: PathBuf,
        db_file_name: Option<String>,
        kv_table_name: Option<String>,
    ) -> io::Result<Self> {
        let (connection, kv_table_name, next_sort_order) =
            open_connection(&data_dir, db_file_name, kv_table_name)?;
        let (sender, receiver) = mpsc::unbounded_channel();
        let is_closed = Arc::new(AtomicBool::new(false));
        let logger = Arc::new(Mutex::new(Arc::new(Logger::new_log_facade())));
        let worker_state = SqliteWorker {
            connection,
            kv_table_name,
            next_sort_order,
            is_closed: Arc::clone(&is_closed),
            logger: Arc::clone(&logger),
        };
        let worker = thread::Builder::new()
            .name("ldk-node-sqlite".to_string())
            .spawn(move || worker_state.run(receiver))
            .map_err(|e| {
                let msg = format!("Failed to spawn SQLite store worker thread: {}", e);
                io::Error::new(io::ErrorKind::Other, msg)
            })?;

        Ok(Self {
            sender: Some(sender),
            worker: Some(worker),
            is_closed,
            data_dir,
            logger,
            #[cfg(test)]
            keep_dir_on_drop: AtomicBool::new(false),
        })
    }

    /// Has the store log to `logger` instead of the `log` facade.
    pub(crate) fn with_logger(self, logger: Arc<Logger>) -> Self {
        *self.logger.lock().unwrap_or_else(PoisonError::into_inner) = logger;
        self
    }

    /// Returns the data directory.
    pub fn get_data_dir(&self) -> PathBuf {
        self.data_dir.clone()
    }

    fn submit<T: Send + 'static>(
        &self,
        valid: io::Result<()>,
        make_cmd: impl FnOnce(oneshot::Sender<io::Result<T>>) -> Command,
    ) -> impl Future<Output = io::Result<T>> + 'static + Send {
        enum Submitted<T> {
            Immediate(io::Result<T>),
            Pending(oneshot::Receiver<io::Result<T>>),
        }

        let submitted = match valid {
            Err(e) => Submitted::Immediate(Err(e)),
            Ok(()) => {
                let (reply_tx, reply_rx) = oneshot::channel();
                if self
                    .sender
                    .as_ref()
                    .is_some_and(|sender| sender.send(make_cmd(reply_tx)).is_ok())
                {
                    Submitted::Pending(reply_rx)
                } else {
                    Submitted::Immediate(Err(worker_closed_error()))
                }
            }
        };
        async move {
            match submitted {
                Submitted::Immediate(res) => res,
                Submitted::Pending(rx) => rx.await.unwrap_or_else(|_| Err(worker_closed_error())),
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn keep_data_dir_on_drop(&self) {
        self.keep_dir_on_drop.store(true, Ordering::Relaxed);
    }

    #[cfg(test)]
    fn enqueue_on_connection(
        &self,
        op: impl FnOnce(&mut Connection) + Send + 'static,
    ) -> oneshot::Receiver<()> {
        let (reply_tx, reply_rx) = oneshot::channel();
        let _ = self
            .sender
            .as_ref()
            .expect("sender live")
            .send(Command::RunOnConnection {
                op: Box::new(op),
                reply: reply_tx,
            });
        reply_rx
    }

    #[cfg(test)]
    fn run_on_connection<R: Send + 'static>(
        &self,
        op: impl FnOnce(&mut Connection) -> R + Send + 'static,
    ) -> R {
        let (result_tx, result_rx) = std::sync::mpsc::channel();
        let _ = self.enqueue_on_connection(move |conn| {
            let _ = result_tx.send(op(conn));
        });
        result_rx.recv().expect("worker exited before running op")
    }

    #[cfg(test)]
    fn flush_for_test(&self) {
        self.run_on_connection(|_| {});
    }
}

// The logger may hold a caller's `LogWriter`, which opts out of both. Nothing in the store depends on its state.
impl RefUnwindSafe for SqliteStore {}
impl UnwindSafe for SqliteStore {}

impl Drop for SqliteStore {
    fn drop(&mut self) {
        // Discard queued lazy removals, close the queue so submitted non-lazy ops drain, then join
        // the worker so `Connection` drops and checkpoints the WAL before `Drop` returns.
        self.is_closed.store(true, Ordering::Release);
        drop(self.sender.take());
        if let Some(worker) = self.worker.take() {
            if let Err(panic) = worker.join() {
                let message = panic
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| panic.downcast_ref::<&str>().copied())
                    .unwrap_or("no message");
                let logger =
                    Arc::clone(&self.logger.lock().unwrap_or_else(PoisonError::into_inner));
                log_error!(logger, "SQLite store worker thread panicked: {}", message);
            }
        }
        #[cfg(test)]
        if !self.keep_dir_on_drop.load(Ordering::Relaxed) {
            if let Err(e) = fs::remove_dir_all(&self.data_dir) {
                println!("Failed to remove test store directory: {}", e);
            }
        }
    }
}

impl KVStore for SqliteStore {
    fn read(
        &self,
        primary_namespace: &str,
        secondary_namespace: &str,
        key: &str,
    ) -> impl Future<Output = Result<Vec<u8>, io::Error>> + 'static + Send {
        let valid =
            check_namespace_key_validity(primary_namespace, secondary_namespace, Some(key), "read")
                .map_err(io::Error::from);
        let primary_namespace = primary_namespace.to_string();
        let secondary_namespace = secondary_namespace.to_string();
        let key = key.to_string();
        self.submit(valid, |reply| Command::Read {
            primary_namespace,
            secondary_namespace,
            key,
            reply,
        })
    }

    fn write(
        &self,
        primary_namespace: &str,
        secondary_namespace: &str,
        key: &str,
        buf: Vec<u8>,
    ) -> impl Future<Output = Result<(), io::Error>> + 'static + Send {
        let valid = check_namespace_key_validity(
            primary_namespace,
            secondary_namespace,
            Some(key),
            "write",
        )
        .map_err(io::Error::from);
        let primary_namespace = primary_namespace.to_string();
        let secondary_namespace = secondary_namespace.to_string();
        let key = key.to_string();
        self.submit(valid, |reply| Command::Write {
            primary_namespace,
            secondary_namespace,
            key,
            buf,
            reply,
        })
    }

    fn remove(
        &self,
        primary_namespace: &str,
        secondary_namespace: &str,
        key: &str,
        lazy: bool,
    ) -> impl Future<Output = Result<(), io::Error>> + 'static + Send {
        enum Removal {
            Queued(io::Result<()>),
            Running(oneshot::Receiver<io::Result<()>>),
        }

        let valid = check_namespace_key_validity(
            primary_namespace,
            secondary_namespace,
            Some(key),
            "remove",
        )
        .map_err(io::Error::from);
        let removal = match valid {
            Err(e) => Removal::Queued(Err(e)),
            Ok(()) if lazy => {
                let cmd = Command::LazyRemove(LazyRemoval {
                    primary_namespace: primary_namespace.to_string(),
                    secondary_namespace: secondary_namespace.to_string(),
                    key: key.to_string(),
                });
                let res = self
                    .sender
                    .as_ref()
                    .filter(|sender| sender.send(cmd).is_ok())
                    .map(|_| ())
                    .ok_or_else(worker_closed_error);
                Removal::Queued(res)
            }
            Ok(()) => {
                let (reply_tx, reply_rx) = oneshot::channel();
                let cmd = Command::Remove {
                    primary_namespace: primary_namespace.to_string(),
                    secondary_namespace: secondary_namespace.to_string(),
                    key: key.to_string(),
                    reply: reply_tx,
                };
                if self
                    .sender
                    .as_ref()
                    .is_some_and(|sender| sender.send(cmd).is_ok())
                {
                    Removal::Running(reply_rx)
                } else {
                    Removal::Queued(Err(worker_closed_error()))
                }
            }
        };

        async move {
            match removal {
                Removal::Queued(res) => res,
                Removal::Running(rx) => rx.await.unwrap_or_else(|_| Err(worker_closed_error())),
            }
        }
    }

    fn list(
        &self,
        primary_namespace: &str,
        secondary_namespace: &str,
    ) -> impl Future<Output = Result<Vec<String>, io::Error>> + 'static + Send {
        let valid =
            check_namespace_key_validity(primary_namespace, secondary_namespace, None, "list")
                .map_err(io::Error::from);
        let primary_namespace = primary_namespace.to_string();
        let secondary_namespace = secondary_namespace.to_string();
        self.submit(valid, |reply| Command::List {
            primary_namespace,
            secondary_namespace,
            reply,
        })
    }
}

impl PaginatedKVStore for SqliteStore {
    fn list_paginated(
        &self,
        primary_namespace: &str,
        secondary_namespace: &str,
        page_token: Option<PageToken>,
    ) -> impl Future<Output = Result<PaginatedListResponse, io::Error>> + 'static + Send {
        let valid = check_namespace_key_validity(
            primary_namespace,
            secondary_namespace,
            None,
            "list_paginated",
        )
        .map_err(io::Error::from);
        let primary_namespace = primary_namespace.to_string();
        let secondary_namespace = secondary_namespace.to_string();
        self.submit(valid, |reply| Command::ListPaginated {
            primary_namespace,
            secondary_namespace,
            page_token,
            reply,
        })
    }
}

impl MigratableKVStore for SqliteStore {
    fn list_all_keys(
        &self,
    ) -> impl Future<Output = Result<Vec<(String, String, String)>, io::Error>> + 'static + Send
    {
        self.submit(Ok(()), |reply| Command::ListAllKeys { reply })
    }
}

impl BatchKVStore for SqliteStore {
    fn write_batch(
        &self,
        ops: Vec<BatchOp>,
    ) -> impl Future<Output = io::Result<()>> + 'static + Send {
        enum BatchSubmit {
            Immediate(io::Result<()>),
            Pending(oneshot::Receiver<io::Result<()>>),
        }

        let submitted = if ops.is_empty() {
            BatchSubmit::Immediate(Ok(()))
        } else {
            match validate_batch_ops(&ops) {
                Err(e) => BatchSubmit::Immediate(Err(e)),
                Ok(()) => {
                    let (reply_tx, reply_rx) = oneshot::channel();
                    if self.sender.as_ref().is_some_and(|sender| {
                        sender
                            .send(Command::WriteBatch {
                                ops,
                                reply: reply_tx,
                            })
                            .is_ok()
                    }) {
                        BatchSubmit::Pending(reply_rx)
                    } else {
                        BatchSubmit::Immediate(Err(worker_closed_error()))
                    }
                }
            }
        };

        async move {
            match submitted {
                BatchSubmit::Immediate(res) => res,
                BatchSubmit::Pending(rx) => rx.await.unwrap_or_else(|_| Err(worker_closed_error())),
            }
        }
    }
}

fn worker_closed_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::BrokenPipe,
        "SQLite store worker thread exited",
    )
}

struct LazyRemoval {
    primary_namespace: String,
    secondary_namespace: String,
    key: String,
}

enum Command {
    LazyRemove(LazyRemoval),
    List {
        primary_namespace: String,
        secondary_namespace: String,
        reply: oneshot::Sender<io::Result<Vec<String>>>,
    },
    ListAllKeys {
        reply: oneshot::Sender<io::Result<Vec<(String, String, String)>>>,
    },
    ListPaginated {
        primary_namespace: String,
        secondary_namespace: String,
        page_token: Option<PageToken>,
        reply: oneshot::Sender<io::Result<PaginatedListResponse>>,
    },
    Read {
        primary_namespace: String,
        secondary_namespace: String,
        key: String,
        reply: oneshot::Sender<io::Result<Vec<u8>>>,
    },
    Remove {
        primary_namespace: String,
        secondary_namespace: String,
        key: String,
        reply: oneshot::Sender<io::Result<()>>,
    },
    #[cfg(test)]
    RunOnConnection {
        op: Box<dyn FnOnce(&mut Connection) + Send>,
        reply: oneshot::Sender<()>,
    },
    Write {
        primary_namespace: String,
        secondary_namespace: String,
        key: String,
        buf: Vec<u8>,
        reply: oneshot::Sender<io::Result<()>>,
    },
    WriteBatch {
        ops: Vec<BatchOp>,
        reply: oneshot::Sender<io::Result<()>>,
    },
}

fn open_connection(
    data_dir: &PathBuf,
    db_file_name: Option<String>,
    kv_table_name: Option<String>,
) -> io::Result<(Connection, String, i64)> {
    let db_file_name = db_file_name.unwrap_or(DEFAULT_SQLITE_DB_FILE_NAME.to_string());
    let mut db_file_path = data_dir.clone();
    db_file_path.push(&db_file_name);
    if db_file_name == ":memory:"
        || db_file_name.starts_with("file:")
        || db_file_path.to_string_lossy().starts_with("file:")
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "SQLite :memory: and file: database names are not supported",
        ));
    }
    let kv_table_name = kv_table_name.unwrap_or(DEFAULT_KV_TABLE_NAME.to_string());

    create_dir_all_private(data_dir).map_err(|e| {
        let msg = format!(
            "Failed to create database destination directory {}: {}",
            data_dir.display(),
            e
        );
        io::Error::new(io::ErrorKind::Other, msg)
    })?;
    #[cfg(unix)]
    match OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&db_file_path)
    {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => {
            let msg = format!(
                "Failed to create database file {}: {}",
                db_file_path.display(),
                e
            );
            return Err(io::Error::new(io::ErrorKind::Other, msg));
        }
    }

    let mut connection = Connection::open(db_file_path.clone()).map_err(|e| {
        let msg = format!(
            "Failed to open/create database file {}: {}",
            db_file_path.display(),
            e
        );
        io::Error::new(io::ErrorKind::Other, msg)
    })?;

    configure_durability(&connection)?;

    let sql = "SELECT user_version FROM pragma_user_version";
    let version_res: u16 = connection
        .query_row(sql, [], |row| row.get(0))
        .map_err(|e| {
            let msg = format!("Failed to read PRAGMA user_version: {}", e);
            io::Error::new(io::ErrorKind::Other, msg)
        })?;

    if version_res == 0 {
        connection
            .pragma_update(None, "user_version", SCHEMA_USER_VERSION)
            .map_err(|e| {
                let msg = format!("Failed to set PRAGMA user_version: {}", e);
                io::Error::new(io::ErrorKind::Other, msg)
            })?;
    } else if version_res < SCHEMA_USER_VERSION {
        migrations::migrate_schema(
            &mut connection,
            &kv_table_name,
            version_res,
            SCHEMA_USER_VERSION,
        )?;
    } else if version_res > SCHEMA_USER_VERSION {
        let msg = format!(
            "Failed to open database: incompatible schema version {}. Expected: {}",
            version_res, SCHEMA_USER_VERSION
        );
        return Err(io::Error::new(io::ErrorKind::Other, msg));
    }

    let sql = format!(
        "CREATE TABLE IF NOT EXISTS {} (
			primary_namespace TEXT NOT NULL,
			secondary_namespace TEXT DEFAULT \"\" NOT NULL,
			key TEXT NOT NULL CHECK (key <> ''),
			value BLOB,
			sort_order INTEGER NOT NULL DEFAULT 0,
			PRIMARY KEY ( primary_namespace, secondary_namespace, key )
			);",
        kv_table_name
    );

    connection.execute(&sql, []).map_err(|e| {
        let msg = format!("Failed to create table {}: {}", kv_table_name, e);
        io::Error::new(io::ErrorKind::Other, msg)
    })?;

    let sql = format!(
        "CREATE INDEX IF NOT EXISTS idx_{}_paginated ON {} (primary_namespace, secondary_namespace, sort_order DESC, key ASC)",
        kv_table_name, kv_table_name
    );

    connection.execute(&sql, []).map_err(|e| {
        let msg = format!("Failed to create index on table {}: {}", kv_table_name, e);
        io::Error::new(io::ErrorKind::Other, msg)
    })?;

    let max_sort_order: i64 = connection
        .query_row(
            &format!("SELECT COALESCE(MAX(sort_order), 0) FROM {}", kv_table_name),
            [],
            |row| row.get(0),
        )
        .map_err(|e| {
            let msg = format!(
                "Failed to read max sort_order from {}: {}",
                kv_table_name, e
            );
            io::Error::new(io::ErrorKind::Other, msg)
        })?;

    Ok((connection, kv_table_name, max_sort_order + 1))
}

struct SqliteWorker {
    connection: Connection,
    kv_table_name: String,
    next_sort_order: i64,
    is_closed: Arc<AtomicBool>,
    logger: Arc<Mutex<Arc<Logger>>>,
}

impl SqliteWorker {
    fn current_logger(&self) -> Arc<Logger> {
        Arc::clone(&self.logger.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn run(mut self, mut receiver: mpsc::UnboundedReceiver<Command>) {
        let mut pending: Option<Command> = None;
        while let Some(cmd) = pending.take().or_else(|| receiver.blocking_recv()) {
            match cmd {
                Command::LazyRemove(first) => {
                    let mut batch = vec![first];
                    while let Ok(next) = receiver.try_recv() {
                        match next {
                            Command::LazyRemove(removal) => batch.push(removal),
                            other => {
                                pending = Some(other);
                                break;
                            }
                        }
                    }
                    if self.is_closed.load(Ordering::Acquire) {
                        let logger = self.current_logger();
                        log_debug!(
                            logger,
                            "Dropped {} lazy removals with the store",
                            batch.len()
                        );
                        continue;
                    }
                    self.run_lazy_batch(&batch);
                }
                Command::List {
                    primary_namespace,
                    secondary_namespace,
                    reply,
                } => {
                    let _ =
                        reply.send(self.list_internal(&primary_namespace, &secondary_namespace));
                }
                Command::ListAllKeys { reply } => {
                    let _ = reply.send(self.list_all_keys_internal());
                }
                Command::ListPaginated {
                    primary_namespace,
                    secondary_namespace,
                    page_token,
                    reply,
                } => {
                    let _ = reply.send(self.list_paginated_internal(
                        &primary_namespace,
                        &secondary_namespace,
                        page_token,
                    ));
                }
                Command::Read {
                    primary_namespace,
                    secondary_namespace,
                    key,
                    reply,
                } => {
                    let _ = reply.send(self.read_internal(
                        &primary_namespace,
                        &secondary_namespace,
                        &key,
                    ));
                }
                Command::Remove {
                    primary_namespace,
                    secondary_namespace,
                    key,
                    reply,
                } => {
                    let _ = reply.send(self.remove_internal(
                        &primary_namespace,
                        &secondary_namespace,
                        &key,
                    ));
                }
                #[cfg(test)]
                Command::RunOnConnection { op, reply } => {
                    op(&mut self.connection);
                    let _ = reply.send(());
                }
                Command::Write {
                    primary_namespace,
                    secondary_namespace,
                    key,
                    buf,
                    reply,
                } => {
                    let _ = reply.send(self.write_internal(
                        &primary_namespace,
                        &secondary_namespace,
                        &key,
                        buf,
                    ));
                }
                Command::WriteBatch { ops, reply } => {
                    let res = self.write_batch_internal(ops);
                    if !self.connection.is_autocommit() {
                        let logger = self.current_logger();
                        log_error!(
                            logger,
                            "A batch write left a transaction open after {:?}",
                            res
                        );
                    }
                    // Assert before replying so a failed rollback drops `reply` (BrokenPipe) and
                    // terminates the worker rather than letting future ops join an open tx.
                    assert!(
                        self.connection.is_autocommit(),
                        "Transaction left open after {:?}",
                        res
                    );
                    let _ = reply.send(res);
                }
            }
        }
    }

    fn read_internal(
        &self,
        primary_namespace: &str,
        secondary_namespace: &str,
        key: &str,
    ) -> io::Result<Vec<u8>> {
        let sql = format!(
            "SELECT value FROM {} WHERE primary_namespace=:primary_namespace AND secondary_namespace=:secondary_namespace AND key=:key;",
            self.kv_table_name
        );

        let mut stmt = self.connection.prepare_cached(&sql).map_err(|e| {
            let msg = format!("Failed to prepare statement: {}", e);
            io::Error::new(io::ErrorKind::Other, msg)
        })?;

        let res = stmt
            .query_row(
                named_params! {
                    ":primary_namespace": primary_namespace,
                    ":secondary_namespace": secondary_namespace,
                    ":key": key,
                },
                |row| row.get(0),
            )
            .map_err(|e| match e {
                sqlite_thin::Error::QueryReturnedNoRows => {
                    let msg = format!(
                        "Failed to read as key could not be found: {}/{}/{}",
                        PrintableString(primary_namespace),
                        PrintableString(secondary_namespace),
                        PrintableString(key)
                    );
                    io::Error::new(io::ErrorKind::NotFound, msg)
                }
                e => {
                    let msg = format!(
                        "Failed to read from key {}/{}/{}: {}",
                        PrintableString(primary_namespace),
                        PrintableString(secondary_namespace),
                        PrintableString(key),
                        e
                    );
                    io::Error::new(io::ErrorKind::Other, msg)
                }
            })?;
        Ok(res)
    }

    fn write_internal(
        &mut self,
        primary_namespace: &str,
        secondary_namespace: &str,
        key: &str,
        buf: Vec<u8>,
    ) -> io::Result<()> {
        let sort_order = self.next_sort_order;
        self.next_sort_order += 1;

        let sql = format!(
            "INSERT INTO {} (primary_namespace, secondary_namespace, key, value, sort_order) \
			 VALUES (:primary_namespace, :secondary_namespace, :key, :value, :sort_order) \
			 ON CONFLICT(primary_namespace, secondary_namespace, key) DO UPDATE SET value = excluded.value;",
            self.kv_table_name
        );

        let mut stmt = self.connection.prepare_cached(&sql).map_err(|e| {
            let msg = format!("Failed to prepare statement: {}", e);
            io::Error::new(io::ErrorKind::Other, msg)
        })?;

        stmt.execute(named_params! {
            ":primary_namespace": primary_namespace,
            ":secondary_namespace": secondary_namespace,
            ":key": key,
            ":value": buf,
            ":sort_order": sort_order,
        })
        .map(|_| ())
        .map_err(|e| {
            let msg = format!(
                "Failed to write to key {}/{}/{}: {}",
                PrintableString(primary_namespace),
                PrintableString(secondary_namespace),
                PrintableString(key),
                e
            );
            io::Error::new(io::ErrorKind::Other, msg)
        })
    }

    fn write_batch_internal(&mut self, ops: Vec<BatchOp>) -> io::Result<()> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| {
                let msg = format!("Failed to start batch transaction: {}", e);
                io::Error::new(io::ErrorKind::Other, msg)
            })?;

        let insert_sql = format!(
            "INSERT INTO {} (primary_namespace, secondary_namespace, key, value, sort_order) \
			 VALUES (:primary_namespace, :secondary_namespace, :key, :value, :sort_order) \
			 ON CONFLICT(primary_namespace, secondary_namespace, key) DO UPDATE SET value = excluded.value;",
            self.kv_table_name
        );
        let delete_sql = format!(
            "DELETE FROM {} WHERE primary_namespace=:primary_namespace AND secondary_namespace=:secondary_namespace AND key=:key;",
            self.kv_table_name
        );

        {
            let mut insert_stmt = transaction.prepare_cached(&insert_sql).map_err(|e| {
                let msg = format!("Failed to prepare batch insert statement: {}", e);
                io::Error::new(io::ErrorKind::Other, msg)
            })?;
            let mut delete_stmt = transaction.prepare_cached(&delete_sql).map_err(|e| {
                let msg = format!("Failed to prepare batch delete statement: {}", e);
                io::Error::new(io::ErrorKind::Other, msg)
            })?;

            for op in ops {
                match op {
                    BatchOp::Put {
                        primary_namespace,
                        secondary_namespace,
                        key,
                        buf,
                    } => {
                        let sort_order = self.next_sort_order;
                        self.next_sort_order =
                            self.next_sort_order.checked_add(1).ok_or_else(|| {
                                io::Error::new(io::ErrorKind::Other, "SQLite sort_order overflowed")
                            })?;
                        insert_stmt
                            .execute(named_params! {
                                ":primary_namespace": primary_namespace,
                                ":secondary_namespace": secondary_namespace,
                                ":key": key,
                                ":value": buf,
                                ":sort_order": sort_order,
                            })
                            .map_err(|e| {
                                let msg = format!(
                                    "Failed to write to key {}/{}/{} in batch: {}",
                                    PrintableString(&primary_namespace),
                                    PrintableString(&secondary_namespace),
                                    PrintableString(&key),
                                    e
                                );
                                io::Error::new(io::ErrorKind::Other, msg)
                            })?;
                    }
                    BatchOp::Remove {
                        primary_namespace,
                        secondary_namespace,
                        key,
                    } => {
                        delete_stmt
                            .execute(named_params! {
                                ":primary_namespace": primary_namespace,
                                ":secondary_namespace": secondary_namespace,
                                ":key": key,
                            })
                            .map_err(|e| {
                                let msg = format!(
                                    "Failed to delete key {}/{}/{} in batch: {}",
                                    PrintableString(&primary_namespace),
                                    PrintableString(&secondary_namespace),
                                    PrintableString(&key),
                                    e
                                );
                                io::Error::new(io::ErrorKind::Other, msg)
                            })?;
                    }
                }
            }
        }

        transaction.commit().map_err(|e| {
            let msg = format!("Failed to commit batch transaction: {}", e);
            io::Error::new(io::ErrorKind::Other, msg)
        })
    }

    fn remove_internal(
        &self,
        primary_namespace: &str,
        secondary_namespace: &str,
        key: &str,
    ) -> io::Result<()> {
        delete_key(
            &self.connection,
            &self.kv_table_name,
            primary_namespace,
            secondary_namespace,
            key,
        )
    }

    fn list_internal(
        &self,
        primary_namespace: &str,
        secondary_namespace: &str,
    ) -> io::Result<Vec<String>> {
        let sql = format!(
            "SELECT key FROM {} WHERE primary_namespace=:primary_namespace AND secondary_namespace=:secondary_namespace",
            self.kv_table_name
        );
        let mut stmt = self.connection.prepare_cached(&sql).map_err(|e| {
            let msg = format!("Failed to prepare statement: {}", e);
            io::Error::new(io::ErrorKind::Other, msg)
        })?;

        let mut keys = Vec::new();

        let rows_iter = stmt
            .query_map(
                named_params! {
                        ":primary_namespace": primary_namespace,
                        ":secondary_namespace": secondary_namespace,
                },
                |row| row.get(0),
            )
            .map_err(|e| {
                let msg = format!("Failed to retrieve queried rows: {}", e);
                io::Error::new(io::ErrorKind::Other, msg)
            })?;

        for k in rows_iter {
            keys.push(k.map_err(|e| {
                let msg = format!("Failed to retrieve queried rows: {}", e);
                io::Error::new(io::ErrorKind::Other, msg)
            })?);
        }

        Ok(keys)
    }

    fn list_all_keys_internal(&self) -> io::Result<Vec<(String, String, String)>> {
        let sql = format!(
            "SELECT primary_namespace, secondary_namespace, key FROM {}",
            self.kv_table_name
        );
        let count_sql = format!("SELECT COUNT(*) FROM {}", self.kv_table_name);
        let count = self
            .connection
            .query_row(&count_sql, [], |row| {
                let count: i64 = row.get(0)?;
                usize::try_from(count)
                    .map_err(|_| sqlite_thin::Error::IntegralValueOutOfRange(0, count))
            })
            .map_err(|e| {
                let msg = format!("Failed to count rows: {}", e);
                io::Error::new(io::ErrorKind::Other, msg)
            })?;

        let mut stmt = self.connection.prepare_cached(&sql).map_err(|e| {
            let msg = format!("Failed to prepare statement: {}", e);
            io::Error::new(io::ErrorKind::Other, msg)
        })?;

        let mut keys = Vec::with_capacity(count);
        let rows_iter = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .map_err(|e| {
                let msg = format!("Failed to retrieve queried rows: {}", e);
                io::Error::new(io::ErrorKind::Other, msg)
            })?;

        for key in rows_iter {
            keys.push(key.map_err(|e| {
                let msg = format!("Failed to retrieve queried rows: {}", e);
                io::Error::new(io::ErrorKind::Other, msg)
            })?);
        }

        Ok(keys)
    }

    fn list_paginated_internal(
        &self,
        primary_namespace: &str,
        secondary_namespace: &str,
        page_token: Option<PageToken>,
    ) -> io::Result<PaginatedListResponse> {
        // Fetch one extra row beyond PAGE_SIZE to determine whether a next page exists.
        let fetch_limit = (PAGE_SIZE + 1) as i64;

        let mut entries: Vec<(String, i64)> = match page_token {
            Some(ref token) => {
                let token_sort_order: i64 = token.as_str().parse().map_err(|_| {
                    let msg = format!("Invalid page token: {}", token.as_str());
                    io::Error::new(io::ErrorKind::InvalidInput, msg)
                })?;
                let sql = format!(
                    "SELECT key, sort_order FROM {} \
					 WHERE primary_namespace=:primary_namespace \
					 AND secondary_namespace=:secondary_namespace \
					 AND sort_order < :token_sort_order \
					 ORDER BY sort_order DESC, key ASC \
					 LIMIT :limit",
                    self.kv_table_name
                );
                let mut stmt = self.connection.prepare_cached(&sql).map_err(|e| {
                    let msg = format!("Failed to prepare statement: {}", e);
                    io::Error::new(io::ErrorKind::Other, msg)
                })?;

                let rows = stmt
                    .query_map(
                        named_params! {
                            ":primary_namespace": primary_namespace,
                            ":secondary_namespace": secondary_namespace,
                            ":token_sort_order": token_sort_order,
                            ":limit": fetch_limit,
                        },
                        |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
                    )
                    .map_err(|e| {
                        let msg = format!("Failed to retrieve queried rows: {}", e);
                        io::Error::new(io::ErrorKind::Other, msg)
                    })?;

                rows.collect::<Result<Vec<_>, _>>().map_err(|e| {
                    let msg = format!("Failed to retrieve queried rows: {}", e);
                    io::Error::new(io::ErrorKind::Other, msg)
                })?
            }
            None => {
                let sql = format!(
                    "SELECT key, sort_order FROM {} \
					 WHERE primary_namespace=:primary_namespace \
					 AND secondary_namespace=:secondary_namespace \
					 ORDER BY sort_order DESC, key ASC \
					 LIMIT :limit",
                    self.kv_table_name
                );
                let mut stmt = self.connection.prepare_cached(&sql).map_err(|e| {
                    let msg = format!("Failed to prepare statement: {}", e);
                    io::Error::new(io::ErrorKind::Other, msg)
                })?;

                let rows = stmt
                    .query_map(
                        named_params! {
                            ":primary_namespace": primary_namespace,
                            ":secondary_namespace": secondary_namespace,
                            ":limit": fetch_limit,
                        },
                        |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
                    )
                    .map_err(|e| {
                        let msg = format!("Failed to retrieve queried rows: {}", e);
                        io::Error::new(io::ErrorKind::Other, msg)
                    })?;

                rows.collect::<Result<Vec<_>, _>>().map_err(|e| {
                    let msg = format!("Failed to retrieve queried rows: {}", e);
                    io::Error::new(io::ErrorKind::Other, msg)
                })?
            }
        };

        let has_more = entries.len() > PAGE_SIZE;
        entries.truncate(PAGE_SIZE);

        let next_page_token = if has_more {
            let (_, last_sort_order) = *entries.last().expect("must be non-empty");
            Some(PageToken::new(last_sort_order.to_string()))
        } else {
            None
        };

        let keys = entries.into_iter().map(|(k, _)| k).collect();
        Ok(PaginatedListResponse {
            keys,
            next_page_token,
        })
    }

    fn run_lazy_batch(&mut self, batch: &[LazyRemoval]) {
        let res = self.delete_and_commit(batch);
        if !self.connection.is_autocommit() {
            let logger = self.current_logger();
            log_error!(
                logger,
                "A batch of {} lazy removals left a transaction open after {:?}",
                batch.len(),
                res
            );
        }
        // A transaction left open would swallow every later write, each reported as done and none durable.
        // Panicking exits the worker and closes its channel, so every later operation fails with BrokenPipe.
        assert!(
            self.connection.is_autocommit(),
            "Transaction left open after {:?}",
            res
        );
        if let Err(e) = res {
            let logger = self.current_logger();
            log_error!(
                logger,
                "Gave up on {} lazy removals, their keys stay: {}",
                batch.len(),
                e
            );
        }
    }

    fn delete_and_commit(&mut self, removals: &[LazyRemoval]) -> io::Result<()> {
        let transaction = self.connection.transaction().map_err(|e| {
            let msg = format!("Failed to start transaction: {}", e);
            io::Error::new(io::ErrorKind::Other, msg)
        })?;
        for removal in removals {
            delete_key(
                &transaction,
                &self.kv_table_name,
                &removal.primary_namespace,
                &removal.secondary_namespace,
                &removal.key,
            )?;
        }
        transaction.commit().map_err(|e| {
            let msg = format!("Failed to commit transaction: {}", e);
            io::Error::new(io::ErrorKind::Other, msg)
        })
    }
}

fn delete_key(
    connection: &Connection,
    kv_table_name: &str,
    primary_namespace: &str,
    secondary_namespace: &str,
    key: &str,
) -> io::Result<()> {
    let sql = format!(
        "DELETE FROM {} WHERE primary_namespace=:primary_namespace AND secondary_namespace=:secondary_namespace AND key=:key;",
        kv_table_name
    );

    let mut stmt = connection.prepare_cached(&sql).map_err(|e| {
        let msg = format!("Failed to prepare statement: {}", e);
        io::Error::new(io::ErrorKind::Other, msg)
    })?;

    stmt.execute(named_params! {
        ":primary_namespace": primary_namespace,
        ":secondary_namespace": secondary_namespace,
        ":key": key,
    })
    .map_err(|e| {
        let msg = format!(
            "Failed to delete key {}/{}/{}: {}",
            PrintableString(primary_namespace),
            PrintableString(secondary_namespace),
            PrintableString(key),
            e
        );
        io::Error::new(io::ErrorKind::Other, msg)
    })?;
    Ok(())
}

#[cfg(test)]
pub(crate) struct TempDirGuard(pub(crate) PathBuf);

#[cfg(test)]
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc as std_mpsc;
    use std::time::Duration;

    use super::*;
    use crate::io::test_utils::{
        do_read_write_remove_list_persist, do_test_store, random_storage_path,
    };

    struct BlockWorker(std_mpsc::Sender<()>);

    impl BlockWorker {
        fn new(store: &SqliteStore) -> Self {
            let (started_tx, started_rx) = std_mpsc::channel();
            let (release_tx, release_rx) = std_mpsc::channel::<()>();
            let _ = store.enqueue_on_connection(move |_| {
                started_tx.send(()).unwrap();
                let _ = release_rx.recv();
            });
            started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            Self(release_tx)
        }
    }

    impl Drop for BlockWorker {
        fn drop(&mut self) {
            let _ = self.0.send(());
        }
    }

    #[tokio::test]
    async fn dropping_the_store_drains_in_flight_writes_and_checkpoints_wal() {
        async fn check_operation(
            operation: impl FnOnce(&SqliteStore) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send>>,
            verify_after_reopen: impl FnOnce(
                &SqliteStore,
            )
                -> std::pin::Pin<Box<dyn Future<Output = ()> + Send>>,
        ) {
            let store = SqliteStore::new(random_storage_path(), None, None).unwrap();
            store.keep_data_dir_on_drop();
            let data_dir = store.get_data_dir();
            let _cleanup = TempDirGuard(data_dir.clone());
            KVStore::write(&store, "test", "", "key", vec![42])
                .await
                .unwrap();

            let db_path = data_dir.join(DEFAULT_SQLITE_DB_FILE_NAME);
            let wal_path = data_dir.join(format!("{DEFAULT_SQLITE_DB_FILE_NAME}-wal"));
            let shm_path = data_dir.join(format!("{DEFAULT_SQLITE_DB_FILE_NAME}-shm"));
            assert!(wal_path.exists());
            assert!(shm_path.exists());

            let blocker = BlockWorker::new(&store);
            let future = operation(&store);
            let (dropped_tx, dropped_rx) = std_mpsc::channel();
            let drop_thread = std::thread::spawn(move || {
                drop(store);
                dropped_tx.send(()).unwrap();
            });
            assert_eq!(
                dropped_rx.recv_timeout(Duration::from_millis(50)),
                Err(std_mpsc::RecvTimeoutError::Timeout)
            );
            drop(blocker);
            dropped_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            drop_thread.join().unwrap();

            assert!(db_path.exists());
            assert!(!wal_path.exists());
            assert!(!shm_path.exists());

            tokio::time::timeout(Duration::from_secs(5), future)
                .await
                .expect("SQLite operation did not complete after store drop");

            let reopened = SqliteStore::new(data_dir, None, None).unwrap();
            reopened.keep_data_dir_on_drop();
            verify_after_reopen(&reopened).await;
        }

        check_operation(
            |store| {
                let future = KVStore::read(store, "test", "", "key");
                Box::pin(async move {
                    assert_eq!(future.await.unwrap(), vec![42]);
                })
            },
            |_| Box::pin(async {}),
        )
        .await;
        check_operation(
            |store| {
                let future = KVStore::write(store, "test", "", "key", vec![43]);
                Box::pin(async move {
                    future.await.unwrap();
                })
            },
            |store| {
                let fut = KVStore::read(store, "test", "", "key");
                Box::pin(async move {
                    assert_eq!(fut.await.unwrap(), vec![43]);
                })
            },
        )
        .await;
        check_operation(
            |store| {
                let future = KVStore::remove(store, "test", "", "key", false);
                Box::pin(async move {
                    future.await.unwrap();
                })
            },
            |store| {
                let fut = KVStore::read(store, "test", "", "key");
                Box::pin(async move {
                    assert_eq!(fut.await.unwrap_err().kind(), io::ErrorKind::NotFound);
                })
            },
        )
        .await;
        check_operation(
            |store| {
                let future = KVStore::list(store, "test", "");
                Box::pin(async move {
                    assert_eq!(future.await.unwrap(), vec!["key"]);
                })
            },
            |_| Box::pin(async {}),
        )
        .await;
        check_operation(
            |store| {
                let future = PaginatedKVStore::list_paginated(store, "test", "", None);
                Box::pin(async move {
                    let page = future.await.unwrap();
                    assert_eq!(page.keys, vec!["key"]);
                    assert!(page.next_page_token.is_none());
                })
            },
            |_| Box::pin(async {}),
        )
        .await;
        check_operation(
            |store| {
                let future = MigratableKVStore::list_all_keys(store);
                Box::pin(async move {
                    assert_eq!(
                        future.await.unwrap(),
                        vec![("test".to_string(), "".to_string(), "key".to_string())]
                    );
                })
            },
            |_| Box::pin(async {}),
        )
        .await;
    }

    #[tokio::test]
    async fn reversed_future_polling_and_discarded_reply_receivers_keep_fifo_durability() {
        let store = SqliteStore::new(random_storage_path(), None, None).unwrap();
        store.keep_data_dir_on_drop();
        let data_dir = store.get_data_dir();
        let _cleanup = TempDirGuard(data_dir.clone());

        let blocker = BlockWorker::new(&store);
        let fut1 = KVStore::write(&store, "test", "", "key", vec![1]);
        let fut2 = KVStore::write(&store, "test", "", "key", vec![2]);
        let fut3 = KVStore::write(&store, "test", "", "key", vec![3]);
        let discarded = KVStore::write(&store, "test", "", "discarded", vec![9]);
        drop(discarded);
        let fut4 = KVStore::remove(&store, "test", "", "key", false);
        let fut5 = KVStore::write(&store, "test", "", "key", vec![4]);
        drop(blocker);

        fut5.await.unwrap();
        fut4.await.unwrap();
        fut3.await.unwrap();
        fut2.await.unwrap();
        fut1.await.unwrap();
        drop(store);

        let reopened = SqliteStore::new(data_dir, None, None).unwrap();
        reopened.keep_data_dir_on_drop();
        assert_eq!(
            KVStore::read(&reopened, "test", "", "key").await.unwrap(),
            vec![4]
        );
        assert_eq!(
            KVStore::read(&reopened, "test", "", "discarded")
                .await
                .unwrap(),
            vec![9]
        );
    }

    #[test]
    fn dropping_the_store_on_a_one_worker_runtime_does_not_deadlock() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let result = runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), async {
                let store = SqliteStore::new(random_storage_path(), None, None).unwrap();
                store.keep_data_dir_on_drop();
                let data_dir = store.get_data_dir();
                let _cleanup = TempDirGuard(data_dir.clone());
                KVStore::write(&store, "test", "", "a", vec![1])
                    .await
                    .unwrap();
                KVStore::remove(&store, "test", "", "a", true)
                    .await
                    .unwrap();
                let pending = KVStore::write(&store, "test", "", "b", vec![2]);
                drop(store);
                pending.await.unwrap();

                let wal_path = data_dir.join(format!("{DEFAULT_SQLITE_DB_FILE_NAME}-wal"));
                let shm_path = data_dir.join(format!("{DEFAULT_SQLITE_DB_FILE_NAME}-shm"));
                assert!(!wal_path.exists());
                assert!(!shm_path.exists());

                let reopened = SqliteStore::new(data_dir, None, None).unwrap();
                reopened.keep_data_dir_on_drop();
                assert_eq!(
                    KVStore::read(&reopened, "test", "", "b").await.unwrap(),
                    vec![2]
                );
            })
            .await
        });
        assert!(
            result.is_ok(),
            "dropping SqliteStore deadlocked on 1 worker"
        );
    }

    #[test]
    fn io_completes_with_a_saturated_caller_blocking_pool() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let store = SqliteStore::new(random_storage_path(), None, None).unwrap();

        let result = runtime.block_on(async move {
            // This synchronous caller occupies the only blocking thread. SQLite must be able
            // to make progress without submitting its I/O to that same pool.
            tokio::task::spawn_blocking(move || {
                tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(async {
                        // The async worker remains free to drive the timeout even if I/O deadlocks.
                        tokio::time::timeout(std::time::Duration::from_secs(5), async {
                            KVStore::write(&store, "test", "", "key", vec![42])
                                .await
                                .unwrap();
                            assert_eq!(
                                KVStore::read(&store, "test", "", "key").await.unwrap(),
                                vec![42]
                            );
                            assert_eq!(
                                KVStore::list(&store, "test", "").await.unwrap(),
                                vec!["key"]
                            );
                            let page = PaginatedKVStore::list_paginated(&store, "test", "", None)
                                .await
                                .unwrap();
                            assert_eq!(page.keys, vec!["key"]);
                            assert_eq!(
                                MigratableKVStore::list_all_keys(&store).await.unwrap(),
                                vec![("test".to_string(), "".to_string(), "key".to_string())]
                            );
                            KVStore::remove(&store, "test", "", "key", false)
                                .await
                                .unwrap();
                            assert!(KVStore::list(&store, "test", "").await.unwrap().is_empty());
                        })
                        .await
                    })
                })
            })
            .await
            .unwrap()
        });
        assert!(
            result.is_ok(),
            "SQLite I/O deadlocked on the caller's blocking pool"
        );
    }

    #[cfg(unix)]
    #[test]
    fn creates_private_database_storage() {
        use std::os::unix::fs::PermissionsExt;

        let mut data_dir = random_storage_path();
        data_dir.push("creates_private_database_storage");
        let db_file_name = "test_db";
        let db_file_path = data_dir.join(db_file_name);
        let _store = SqliteStore::new(
            data_dir.clone(),
            Some(db_file_name.to_string()),
            Some("test_table".to_string()),
        )
        .unwrap();

        let dir_mode = data_dir.metadata().unwrap().permissions().mode();
        let file_mode = db_file_path.metadata().unwrap().permissions().mode();
        assert_eq!(dir_mode & 0o077, 0);
        assert_eq!(file_mode & 0o077, 0);
    }

    #[test]
    fn rejects_sqlite_pseudo_filenames() {
        for (data_dir, db_file_name) in [
            (random_storage_path(), ":memory:"),
            (random_storage_path(), "file:/tmp/node.db?mode=rwc"),
            (PathBuf::from("file:."), "test_db"),
        ] {
            let result = SqliteStore::new(
                data_dir.clone(),
                Some(db_file_name.to_string()),
                Some("test_table".to_string()),
            );
            let error = match result {
                Ok(_) => panic!("SQLite pseudo-filename was accepted"),
                Err(e) => e,
            };

            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            assert!(!data_dir.exists());
        }
    }

    #[tokio::test]
    async fn read_write_remove_list_persist() {
        let mut temp_path = random_storage_path();
        temp_path.push("read_write_remove_list_persist");
        let store = SqliteStore::new(
            temp_path,
            Some("test_db".to_string()),
            Some("test_table".to_string()),
        )
        .unwrap();
        do_read_write_remove_list_persist(&store).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_sqlite_store() {
        let mut temp_path = random_storage_path();
        temp_path.push("test_sqlite_store");
        let store_0 = SqliteStore::new(
            temp_path.clone(),
            Some("test_db_0".to_string()),
            Some("test_table".to_string()),
        )
        .unwrap();
        let store_1 = SqliteStore::new(
            temp_path,
            Some("test_db_1".to_string()),
            Some("test_table".to_string()),
        )
        .unwrap();
        do_test_store(&store_0, &store_1)
    }

    #[tokio::test]
    async fn test_sqlite_store_list_all_keys() {
        let mut temp_path = random_storage_path();
        temp_path.push("test_sqlite_store_list_all_keys");
        let store = SqliteStore::new(
            temp_path,
            Some("test_db".to_string()),
            Some("test_table".to_string()),
        )
        .unwrap();

        KVStore::write(&store, "ns_a", "sub_a", "key_a", vec![1u8])
            .await
            .unwrap();
        KVStore::write(&store, "ns_a", "sub_b", "key_b", vec![2u8])
            .await
            .unwrap();
        KVStore::write(&store, "ns_b", "", "key_c", vec![3u8])
            .await
            .unwrap();

        let mut keys = MigratableKVStore::list_all_keys(&store).await.unwrap();
        keys.sort();

        assert_eq!(
            keys,
            vec![
                ("ns_a".to_string(), "sub_a".to_string(), "key_a".to_string()),
                ("ns_a".to_string(), "sub_b".to_string(), "key_b".to_string()),
                ("ns_b".to_string(), "".to_string(), "key_c".to_string()),
            ]
        );
    }

    #[tokio::test]
    async fn test_sqlite_store_paginated_listing() {
        let mut temp_path = random_storage_path();
        temp_path.push("test_sqlite_store_paginated_listing");
        let store = SqliteStore::new(
            temp_path,
            Some("test_db".to_string()),
            Some("test_table".to_string()),
        )
        .unwrap();

        let primary_namespace = "test_ns";
        let secondary_namespace = "test_sub";
        let num_entries = 225;

        for i in 0..num_entries {
            let key = format!("key_{:04}", i);
            let data = vec![i as u8; 32];
            KVStore::write(&store, primary_namespace, secondary_namespace, &key, data)
                .await
                .unwrap();
        }

        // Paginate through all entries and collect them
        let mut all_keys = Vec::new();
        let mut page_token = None;
        let mut page_count = 0;

        loop {
            let response = PaginatedKVStore::list_paginated(
                &store,
                primary_namespace,
                secondary_namespace,
                page_token,
            )
            .await
            .unwrap();

            all_keys.extend(response.keys.clone());
            page_count += 1;

            match response.next_page_token {
                Some(token) => page_token = Some(token),
                None => break,
            }
        }

        // Verify we got exactly the right number of entries
        assert_eq!(all_keys.len(), num_entries);

        // Verify correct number of pages (225 entries at 50 per page = 5 pages)
        assert_eq!(page_count, 5);

        // Verify no duplicates
        let mut unique_keys = all_keys.clone();
        unique_keys.sort();
        unique_keys.dedup();
        assert_eq!(unique_keys.len(), num_entries);

        // Verify ordering: newest first (highest sort_order first).
        // Since we wrote key_0000 first and key_0249 last, key_0249 should appear first
        // in the paginated results.
        assert_eq!(all_keys[0], format!("key_{:04}", num_entries - 1));
        assert_eq!(all_keys[num_entries - 1], "key_0000");
    }

    #[tokio::test]
    async fn test_sqlite_store_paginated_update_preserves_order() {
        let mut temp_path = random_storage_path();
        temp_path.push("test_sqlite_store_paginated_update");
        let store = SqliteStore::new(
            temp_path,
            Some("test_db".to_string()),
            Some("test_table".to_string()),
        )
        .unwrap();

        let primary_namespace = "test_ns";
        let secondary_namespace = "test_sub";

        KVStore::write(
            &store,
            primary_namespace,
            secondary_namespace,
            "first",
            vec![1u8; 8],
        )
        .await
        .unwrap();
        KVStore::write(
            &store,
            primary_namespace,
            secondary_namespace,
            "second",
            vec![2u8; 8],
        )
        .await
        .unwrap();
        KVStore::write(
            &store,
            primary_namespace,
            secondary_namespace,
            "third",
            vec![3u8; 8],
        )
        .await
        .unwrap();

        // Update the first entry
        KVStore::write(
            &store,
            primary_namespace,
            secondary_namespace,
            "first",
            vec![99u8; 8],
        )
        .await
        .unwrap();

        // Paginated listing should still show "first" with its original creation order
        let response =
            PaginatedKVStore::list_paginated(&store, primary_namespace, secondary_namespace, None)
                .await
                .unwrap();

        // Newest first: third, second, first
        assert_eq!(response.keys, vec!["third", "second", "first"]);

        // Verify the updated value was persisted
        let data = KVStore::read(&store, primary_namespace, secondary_namespace, "first")
            .await
            .unwrap();
        assert_eq!(data, vec![99u8; 8]);
    }

    #[tokio::test]
    async fn test_sqlite_store_paginated_empty_namespace() {
        let mut temp_path = random_storage_path();
        temp_path.push("test_sqlite_store_paginated_empty");
        let store = SqliteStore::new(
            temp_path,
            Some("test_db".to_string()),
            Some("test_table".to_string()),
        )
        .unwrap();

        // Paginating an empty or unknown namespace returns an empty result with no token.
        let response = PaginatedKVStore::list_paginated(&store, "nonexistent", "ns", None)
            .await
            .unwrap();
        assert!(response.keys.is_empty());
        assert!(response.next_page_token.is_none());
    }

    #[tokio::test]
    async fn test_sqlite_store_paginated_namespace_isolation() {
        let mut temp_path = random_storage_path();
        temp_path.push("test_sqlite_store_paginated_isolation");
        let store = SqliteStore::new(
            temp_path,
            Some("test_db".to_string()),
            Some("test_table".to_string()),
        )
        .unwrap();

        KVStore::write(&store, "ns_a", "sub", "key_1", vec![1u8; 8])
            .await
            .unwrap();
        KVStore::write(&store, "ns_a", "sub", "key_2", vec![2u8; 8])
            .await
            .unwrap();
        KVStore::write(&store, "ns_b", "sub", "key_3", vec![3u8; 8])
            .await
            .unwrap();
        KVStore::write(&store, "ns_a", "other", "key_4", vec![4u8; 8])
            .await
            .unwrap();

        // ns_a/sub should only contain key_1 and key_2 (newest first).
        let response = PaginatedKVStore::list_paginated(&store, "ns_a", "sub", None)
            .await
            .unwrap();
        assert_eq!(response.keys, vec!["key_2", "key_1"]);
        assert!(response.next_page_token.is_none());

        // ns_b/sub should only contain key_3.
        let response = PaginatedKVStore::list_paginated(&store, "ns_b", "sub", None)
            .await
            .unwrap();
        assert_eq!(response.keys, vec!["key_3"]);

        // ns_a/other should only contain key_4.
        let response = PaginatedKVStore::list_paginated(&store, "ns_a", "other", None)
            .await
            .unwrap();
        assert_eq!(response.keys, vec!["key_4"]);
    }

    #[tokio::test]
    async fn test_sqlite_store_paginated_removal() {
        let mut temp_path = random_storage_path();
        temp_path.push("test_sqlite_store_paginated_removal");
        let store = SqliteStore::new(
            temp_path,
            Some("test_db".to_string()),
            Some("test_table".to_string()),
        )
        .unwrap();

        let ns = "test_ns";
        let sub = "test_sub";

        KVStore::write(&store, ns, sub, "a", vec![1u8; 8])
            .await
            .unwrap();
        KVStore::write(&store, ns, sub, "b", vec![2u8; 8])
            .await
            .unwrap();
        KVStore::write(&store, ns, sub, "c", vec![3u8; 8])
            .await
            .unwrap();

        KVStore::remove(&store, ns, sub, "b", false).await.unwrap();

        let response = PaginatedKVStore::list_paginated(&store, ns, sub, None)
            .await
            .unwrap();
        assert_eq!(response.keys, vec!["c", "a"]);
        assert!(response.next_page_token.is_none());
    }

    #[tokio::test]
    async fn test_sqlite_store_paginated_exact_page_boundary() {
        let mut temp_path = random_storage_path();
        temp_path.push("test_sqlite_store_paginated_boundary");
        let store = SqliteStore::new(
            temp_path,
            Some("test_db".to_string()),
            Some("test_table".to_string()),
        )
        .unwrap();

        let ns = "test_ns";
        let sub = "test_sub";

        // Write exactly PAGE_SIZE entries (50).
        for i in 0..PAGE_SIZE {
            let key = format!("key_{:04}", i);
            KVStore::write(&store, ns, sub, &key, vec![i as u8; 8])
                .await
                .unwrap();
        }

        // Exactly PAGE_SIZE entries: all returned in one page with no next-page token.
        let response = PaginatedKVStore::list_paginated(&store, ns, sub, None)
            .await
            .unwrap();
        assert_eq!(response.keys.len(), PAGE_SIZE);
        assert!(response.next_page_token.is_none());

        // Add one more entry (PAGE_SIZE + 1 total). First page should now have a token.
        KVStore::write(&store, ns, sub, "key_extra", vec![0u8; 8])
            .await
            .unwrap();
        let response = PaginatedKVStore::list_paginated(&store, ns, sub, None)
            .await
            .unwrap();
        assert_eq!(response.keys.len(), PAGE_SIZE);
        assert!(response.next_page_token.is_some());

        // Second page should have exactly 1 entry and no token.
        let response = PaginatedKVStore::list_paginated(&store, ns, sub, response.next_page_token)
            .await
            .unwrap();
        assert_eq!(response.keys.len(), 1);
        assert!(response.next_page_token.is_none());
    }

    #[tokio::test]
    async fn test_sqlite_store_paginated_fewer_than_page_size() {
        let mut temp_path = random_storage_path();
        temp_path.push("test_sqlite_store_paginated_few");
        let store = SqliteStore::new(
            temp_path,
            Some("test_db".to_string()),
            Some("test_table".to_string()),
        )
        .unwrap();

        let ns = "test_ns";
        let sub = "test_sub";

        // Write fewer entries than PAGE_SIZE.
        for i in 0..5 {
            let key = format!("key_{}", i);
            KVStore::write(&store, ns, sub, &key, vec![i as u8; 8])
                .await
                .unwrap();
        }

        let response = PaginatedKVStore::list_paginated(&store, ns, sub, None)
            .await
            .unwrap();
        assert_eq!(response.keys.len(), 5);
        // Fewer than PAGE_SIZE means no next page.
        assert!(response.next_page_token.is_none());
        // Newest first.
        assert_eq!(
            response.keys,
            vec!["key_4", "key_3", "key_2", "key_1", "key_0"]
        );
    }

    #[tokio::test]
    async fn test_sqlite_store_write_version_persists_across_restart() {
        let mut temp_path = random_storage_path();
        temp_path.push("test_sqlite_store_write_version_restart");

        let primary_namespace = "test_ns";
        let secondary_namespace = "test_sub";

        {
            let store = SqliteStore::new(
                temp_path.clone(),
                Some("test_db".to_string()),
                Some("test_table".to_string()),
            )
            .unwrap();

            KVStore::write(
                &store,
                primary_namespace,
                secondary_namespace,
                "key_a",
                vec![1u8; 8],
            )
            .await
            .unwrap();
            KVStore::write(
                &store,
                primary_namespace,
                secondary_namespace,
                "key_b",
                vec![2u8; 8],
            )
            .await
            .unwrap();

            // Don't drop/cleanup since we want to reopen
            std::mem::forget(store);
        }

        // Open a new store instance on the same database and write more
        {
            let store = SqliteStore::new(
                temp_path,
                Some("test_db".to_string()),
                Some("test_table".to_string()),
            )
            .unwrap();

            KVStore::write(
                &store,
                primary_namespace,
                secondary_namespace,
                "key_c",
                vec![3u8; 8],
            )
            .await
            .unwrap();

            // Paginated listing should show newest first: key_c, key_b, key_a
            let response = PaginatedKVStore::list_paginated(
                &store,
                primary_namespace,
                secondary_namespace,
                None,
            )
            .await
            .unwrap();

            assert_eq!(response.keys, vec!["key_c", "key_b", "key_a"]);
        }
    }

    fn read_user_version(connection: &Connection) -> u16 {
        connection
            .query_row("SELECT user_version FROM pragma_user_version", [], |row| {
                row.get(0)
            })
            .unwrap()
    }

    #[tokio::test]
    async fn value_edge_cases_persist_as_blobs() {
        let mut temp_path = random_storage_path();
        temp_path.push("value_edge_cases_persist_as_blobs");
        let db_file_name = "test_db".to_string();
        let kv_table_name = "test_table".to_string();

        let ns = "test_ns";
        let sub = "test_sub";
        let values: Vec<(&str, Vec<u8>)> = vec![
            ("empty", Vec::new()),
            ("nul_bytes", vec![0u8; 64]),
            ("all_bytes", (0..=u8::MAX).collect()),
            (
                "large",
                (0..8 * 1024 * 1024).map(|i| (i % 251) as u8).collect(),
            ),
        ];

        {
            let store = SqliteStore::new(
                temp_path.clone(),
                Some(db_file_name.clone()),
                Some(kv_table_name.clone()),
            )
            .unwrap();

            for (key, value) in &values {
                KVStore::write(&store, ns, sub, key, value.clone())
                    .await
                    .unwrap();
                assert_eq!(&KVStore::read(&store, ns, sub, key).await.unwrap(), value);
            }

            // Replacing a large value with a shorter one must not leave stale bytes behind.
            KVStore::write(&store, ns, sub, "shrunk", vec![7u8; 1024 * 1024])
                .await
                .unwrap();
            KVStore::write(&store, ns, sub, "shrunk", vec![8u8; 3])
                .await
                .unwrap();

            // Don't drop/cleanup since we want to reopen
            std::mem::forget(store);
        }

        {
            // Values of any length, including zero, need to be stored as BLOBs rather than as
            // NULL or TEXT, as they otherwise couldn't be read back.
            let connection = Connection::open(temp_path.join(&db_file_name)).unwrap();
            assert_eq!(read_user_version(&connection), SCHEMA_USER_VERSION);

            let sql = format!(
                "SELECT typeof(value), length(value) FROM {} WHERE key=:key;",
                kv_table_name
            );
            let mut stmt = connection.prepare_cached(&sql).unwrap();
            let expected = values.iter().map(|(key, value)| (*key, value.len()));
            for (key, expected_len) in expected.chain(std::iter::once(("shrunk", 3))) {
                let (value_type, len): (String, i64) = stmt
                    .query_row(named_params! { ":key": key }, |row| {
                        Ok((row.get(0)?, row.get(1)?))
                    })
                    .unwrap();
                assert_eq!(value_type, "blob", "unexpected storage class for {}", key);
                assert_eq!(len as usize, expected_len, "unexpected length for {}", key);
            }
        }

        let store = SqliteStore::new(temp_path, Some(db_file_name), Some(kv_table_name)).unwrap();
        for (key, value) in &values {
            assert_eq!(&KVStore::read(&store, ns, sub, key).await.unwrap(), value);
        }
        assert_eq!(
            KVStore::read(&store, ns, sub, "shrunk").await.unwrap(),
            vec![8u8; 3]
        );

        let mut listed_keys = KVStore::list(&store, ns, sub).await.unwrap();
        listed_keys.sort();
        assert_eq!(
            listed_keys,
            vec!["all_bytes", "empty", "large", "nul_bytes", "shrunk"]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn write_waits_for_lock_held_by_other_connection() {
        use std::time::{Duration, Instant};

        let mut temp_path = random_storage_path();
        temp_path.push("write_waits_for_lock_held_by_other_connection");
        let db_file_name = "test_db".to_string();

        let store = SqliteStore::new(
            temp_path.clone(),
            Some(db_file_name.clone()),
            Some("test_table".to_string()),
        )
        .unwrap();
        KVStore::write(&store, "test_ns", "", "key_a", vec![1u8; 8])
            .await
            .unwrap();

        let competing_connection = Connection::open(temp_path.join(&db_file_name)).unwrap();
        competing_connection
            .execute_batch("BEGIN IMMEDIATE")
            .unwrap();

        let hold_duration = Duration::from_millis(500);
        let start = Instant::now();
        let competing_thread = std::thread::spawn(move || {
            std::thread::sleep(hold_duration);
            competing_connection.execute_batch("COMMIT").unwrap();
        });

        // Rather than failing right away, the write needs to wait for the lock to be released.
        KVStore::write(&store, "test_ns", "", "key_b", vec![2u8; 8])
            .await
            .unwrap();
        assert!(start.elapsed() >= hold_duration);
        competing_thread.join().unwrap();

        assert_eq!(
            KVStore::read(&store, "test_ns", "", "key_a").await.unwrap(),
            vec![1u8; 8]
        );
        assert_eq!(
            KVStore::read(&store, "test_ns", "", "key_b").await.unwrap(),
            vec![2u8; 8]
        );
    }

    fn read_durability_pragmas(connection: &Connection) -> (String, i64) {
        let journal_mode: String = connection
            .pragma_query_value(Some(DatabaseName::Main), "journal_mode", |row| row.get(0))
            .unwrap();
        let synchronous: i64 = connection
            .pragma_query_value(Some(DatabaseName::Main), "synchronous", |row| row.get(0))
            .unwrap();
        (journal_mode, synchronous)
    }

    #[test]
    fn new_store_enables_wal_and_full_synchronous() {
        let mut temp_path = random_storage_path();
        temp_path.push("new_store_enables_wal_and_full_synchronous");
        let store = SqliteStore::new(
            temp_path,
            Some("test_db".to_string()),
            Some("test_table".to_string()),
        )
        .unwrap();

        let (journal_mode, synchronous) =
            store.run_on_connection(|conn| read_durability_pragmas(conn));
        assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
        assert_eq!(synchronous, REQUESTED_SYNCHRONOUS_CODE);
    }

    #[tokio::test]
    async fn existing_delete_mode_store_transitions_to_wal_and_full_synchronous() {
        let mut temp_path = random_storage_path();
        temp_path.push("existing_delete_mode_store_transitions_to_wal_and_full_synchronous");
        let db_file_name = "test_db".to_string();
        let kv_table_name = "test_table".to_string();
        fs::create_dir_all(&temp_path).unwrap();
        let db_file_path = temp_path.join(&db_file_name);

        {
            let conn = Connection::open(&db_file_path).unwrap();
            let mode: String = conn
                .pragma_update_and_check(
                    Some(DatabaseName::Main),
                    "journal_mode",
                    "DELETE",
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(mode.to_ascii_lowercase(), "delete");
            conn.pragma_update(None, "user_version", SCHEMA_USER_VERSION)
                .unwrap();
            conn.execute(
                &format!(
                    "CREATE TABLE {} (
						primary_namespace TEXT NOT NULL,
						secondary_namespace TEXT DEFAULT \"\" NOT NULL,
						key TEXT NOT NULL CHECK (key <> ''),
						value BLOB,
						sort_order INTEGER NOT NULL DEFAULT 0,
						PRIMARY KEY ( primary_namespace, secondary_namespace, key )
					);",
                    kv_table_name
                ),
                [],
            )
            .unwrap();
            conn.execute(
                &format!(
					"INSERT INTO {} (primary_namespace, secondary_namespace, key, value, sort_order) \
					 VALUES ('ns', '', 'k', X'2A2B', 1);",
					kv_table_name
				),
                [],
            )
            .unwrap();
        }

        let store = SqliteStore::new(temp_path, Some(db_file_name), Some(kv_table_name)).unwrap();

        let (journal_mode, synchronous) =
            store.run_on_connection(|conn| read_durability_pragmas(conn));
        assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
        assert_eq!(synchronous, REQUESTED_SYNCHRONOUS_CODE);
        assert_eq!(
            KVStore::read(&store, "ns", "", "k").await.unwrap(),
            vec![0x2a, 0x2b]
        );

        KVStore::write(&store, "ns", "", "k2", vec![0x3c])
            .await
            .unwrap();
        let wal_path = PathBuf::from(format!("{}-wal", db_file_path.display()));
        assert!(
            wal_path.exists(),
            "expected WAL sidecar at {}",
            wal_path.display()
        );

        let second_conn = Connection::open(&db_file_path).unwrap();
        let persisted_mode: String = second_conn
            .pragma_query_value(Some(DatabaseName::Main), "journal_mode", |row| row.get(0))
            .unwrap();
        assert_eq!(persisted_mode.to_ascii_lowercase(), "wal");
    }

    #[test]
    fn configure_durability_refuses_in_memory_journal_mode_fallback() {
        let conn = Connection::open_in_memory().unwrap();
        let err = configure_durability(&conn).unwrap_err();
        let mismatch = err
            .get_ref()
            .and_then(|source| source.downcast_ref::<DurabilityModeError>())
            .expect("expected DurabilityModeError");
        assert_eq!(
            mismatch,
            &DurabilityModeError::JournalModeMismatch {
                requested: "wal",
                effective: "memory".to_string(),
            }
        );
        let displayed = mismatch.to_string();
        assert!(
            displayed.contains("\"wal\""),
            "unexpected display: {}",
            displayed
        );
        assert!(
            displayed.contains("\"memory\""),
            "unexpected display: {}",
            displayed
        );
    }

    #[cfg(unix)]
    #[test]
    fn configure_durability_refuses_vfs_without_wal_support() {
        let mut temp_path = random_storage_path();
        temp_path.push("configure_durability_refuses_vfs_without_wal_support");
        fs::create_dir_all(&temp_path).unwrap();
        let db_file_path = temp_path.join("test_db");
        let uri = format!("file:{}?vfs=unix-none", db_file_path.display());
        let conn = Connection::open(&uri).unwrap();
        let err = configure_durability(&conn).unwrap_err();
        drop(conn);
        let _ = fs::remove_dir_all(&temp_path);

        let mismatch = err
            .get_ref()
            .and_then(|source| source.downcast_ref::<DurabilityModeError>())
            .expect("expected DurabilityModeError");
        assert_eq!(
            mismatch,
            &DurabilityModeError::JournalModeMismatch {
                requested: "wal",
                effective: "delete".to_string(),
            }
        );
    }

    #[test]
    fn verify_synchronous_refuses_mismatch() {
        assert_eq!(verify_synchronous_code(REQUESTED_SYNCHRONOUS_CODE), Ok(()));
        let err = verify_synchronous_code(1).unwrap_err();
        assert_eq!(
            err,
            DurabilityModeError::SynchronousMismatch {
                requested: "FULL",
                requested_code: 2,
                effective_code: 1,
            }
        );
        let displayed = err.to_string();
        assert!(
            displayed.contains("FULL (2)"),
            "unexpected display: {}",
            displayed
        );
        assert!(
            displayed.contains("NORMAL (1)"),
            "unexpected display: {}",
            displayed
        );
    }
}

#[cfg(test)]
mod lazy_removal_tests {
    use std::path::Path;
    use std::sync::mpsc as std_mpsc;
    use std::time::{Duration, Instant};

    use lightning::ln::functional_test_utils::{
        create_announced_chan_between_nodes, create_chanmon_cfgs, create_network, create_node_cfgs,
        create_node_chanmgrs, send_payment,
    };
    use lightning::util::persist::{
        KVStoreSync, MonitorUpdatingPersister, CHANNEL_MONITOR_UPDATE_PERSISTENCE_PRIMARY_NAMESPACE,
    };
    use lightning::util::test_utils::TestChainMonitor;

    use super::*;
    use crate::io::test_utils::random_storage_path;
    use crate::logger::{LogRecord, LogWriter};

    const DEADLINE: Duration = Duration::from_secs(10);

    fn new_store() -> SqliteStore {
        SqliteStore::new(random_storage_path(), None, None).unwrap()
    }

    async fn promptly<T>(call: impl Future<Output = io::Result<T>>) -> T {
        let result = tokio::time::timeout(DEADLINE, call).await;
        result.expect("the call waited for a batch").unwrap()
    }

    async fn write(store: &SqliteStore, key: &str, value: u8) {
        promptly(KVStore::write(store, "test", "", key, vec![value])).await
    }

    async fn remove_lazily(store: &SqliteStore, key: &str) {
        promptly(KVStore::remove(store, "test", "", key, true)).await
    }

    async fn read(store: &SqliteStore, key: &str) -> Option<u8> {
        match KVStore::read(store, "test", "", key).await {
            Ok(value) => Some(value[0]),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => panic!("failed to read {key}: {e}"),
        }
    }

    fn wait_until(what: &str, condition: impl Fn() -> bool) {
        let deadline = Instant::now() + DEADLINE;
        while !condition() {
            assert!(Instant::now() < deadline, "timed out waiting until {what}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Blocks the single SQLite worker thread until dropped.
    struct BlockWorker(std_mpsc::Sender<()>);

    impl BlockWorker {
        fn new(store: &SqliteStore) -> Self {
            let (started_tx, started_rx) = std_mpsc::channel();
            let (release_tx, release_rx) = std_mpsc::channel::<()>();
            let _ = store.enqueue_on_connection(move |_| {
                started_tx.send(()).unwrap();
                let _ = release_rx.recv();
            });
            started_rx.recv_timeout(DEADLINE).unwrap();
            Self(release_tx)
        }
    }

    impl Drop for BlockWorker {
        fn drop(&mut self) {
            let _ = self.0.send(());
        }
    }

    /// The offsets in the write-ahead log at which its commits end.
    /// See https://www.sqlite.org/fileformat2.html#the_write_ahead_log.
    fn commit_ends(wal: &[u8]) -> Vec<usize> {
        let u32_at =
            |offset: usize| u32::from_be_bytes(wal[offset..offset + 4].try_into().unwrap());
        let frame_len = 24 + u32_at(8) as usize;
        let frames = (32..wal.len()).step_by(frame_len);
        // Only the last frame of a commit has the size of the database after it.
        frames
            .filter(|frame| u32_at(frame + 4) != 0)
            .map(|frame| frame + frame_len)
            .collect()
    }

    fn read_wal(data_dir: &Path) -> Vec<u8> {
        fs::read(data_dir.join(format!("{DEFAULT_SQLITE_DB_FILE_NAME}-wal"))).unwrap()
    }

    #[derive(Default)]
    struct CollectingLogger(Mutex<Vec<String>>);

    fn new_logged_store() -> (SqliteStore, Arc<CollectingLogger>) {
        let logs = Arc::new(CollectingLogger::default());
        let writer = Arc::clone(&logs) as Arc<dyn LogWriter>;
        (
            new_store().with_logger(Arc::new(Logger::new_custom_writer(writer))),
            logs,
        )
    }

    fn wait_for_logs(logs: &CollectingLogger, count: usize) -> Vec<String> {
        wait_until("the batch is logged", || {
            logs.0.lock().unwrap().len() >= count
        });
        logs.0.lock().unwrap().clone()
    }

    impl LogWriter for CollectingLogger {
        fn log(&self, record: LogRecord) {
            self.0
                .lock()
                .unwrap()
                .push(format!("{} {}", record.level, record.args));
        }
    }

    #[tokio::test]
    async fn waiting_removals_run_in_one_commit_without_the_caller() {
        let store = new_store();
        let keys = (0..101).map(|i| format!("key_{i}")).collect::<Vec<_>>();
        for key in &keys {
            write(&store, key, 1).await;
        }
        let commits_before = commit_ends(&read_wal(&store.get_data_dir())).len();

        let blocker = BlockWorker::new(&store);
        for key in &keys {
            remove_lazily(&store, key).await;
        }
        let reader =
            Connection::open(store.get_data_dir().join(DEFAULT_SQLITE_DB_FILE_NAME)).unwrap();
        let count: i64 = reader
            .query_row(
                &format!("SELECT COUNT(*) FROM {DEFAULT_KV_TABLE_NAME}"),
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 101);
        drop(reader);
        drop(blocker);

        store.flush_for_test();
        assert_eq!(
            KVStore::list(&store, "test", "").await.unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(
            commit_ends(&read_wal(&store.get_data_dir())).len(),
            commits_before + 1
        );
    }

    #[tokio::test]
    async fn lazy_removal_and_write_interleaving_keeps_exact_fifo_order() {
        let store = new_store();
        for key in ["a", "b", "c", "d"] {
            write(&store, key, 1).await;
        }
        let commits_before = commit_ends(&read_wal(&store.get_data_dir())).len();

        let blocker = BlockWorker::new(&store);
        remove_lazily(&store, "a").await;
        remove_lazily(&store, "b").await;
        let write_a = KVStore::write(&store, "test", "", "a", vec![2]);
        let read_a = KVStore::read(&store, "test", "", "a");
        remove_lazily(&store, "c").await;
        remove_lazily(&store, "d").await;
        let write_c = KVStore::write(&store, "test", "", "c", vec![3]);
        remove_lazily(&store, "a").await;
        drop(blocker);

        promptly(write_a).await;
        assert_eq!(promptly(read_a).await, vec![2]);
        promptly(write_c).await;
        store.flush_for_test();

        assert_eq!(read(&store, "a").await, None);
        assert_eq!(read(&store, "b").await, None);
        assert_eq!(read(&store, "c").await, Some(3));
        assert_eq!(read(&store, "d").await, None);
        // 5 commits total: batch(a,b), write(a), batch(c,d), write(c), batch(a).
        assert_eq!(
            commit_ends(&read_wal(&store.get_data_dir())).len(),
            commits_before + 5
        );
    }

    #[tokio::test]
    async fn a_write_after_a_waiting_removal_survives() {
        let store = new_store();
        write(&store, "key", 1).await;

        let blocker = BlockWorker::new(&store);
        remove_lazily(&store, "key").await;
        let rewrite = KVStore::write(&store, "test", "", "key", vec![2]);
        drop(blocker);

        promptly(rewrite).await;
        store.flush_for_test();
        assert_eq!(read(&store, "key").await, Some(2));
    }

    #[tokio::test]
    async fn a_write_issued_before_a_removal_does_not_come_back() {
        let store = new_store();
        write(&store, "key", 1).await;

        let blocker = BlockWorker::new(&store);
        let rewrite = KVStore::write(&store, "test", "", "key", vec![2]);
        remove_lazily(&store, "key").await;
        drop(blocker);

        promptly(rewrite).await;
        store.flush_for_test();
        assert_eq!(read(&store, "key").await, None);
    }

    #[tokio::test]
    async fn the_last_of_two_waiting_removals_of_a_key_counts() {
        let store = new_store();
        write(&store, "key", 1).await;

        let blocker = BlockWorker::new(&store);
        remove_lazily(&store, "key").await;
        let rewrite = KVStore::write(&store, "test", "", "key", vec![2]);
        remove_lazily(&store, "key").await;
        drop(blocker);

        promptly(rewrite).await;
        store.flush_for_test();
        assert_eq!(read(&store, "key").await, None);
    }

    #[tokio::test]
    async fn a_failed_batch_removes_nothing_and_is_logged() {
        let (store, logs) = new_logged_store();
        let keys = (0..101).map(|i| format!("key_{i}")).collect::<Vec<_>>();
        for key in &keys {
            write(&store, key, 1).await;
        }
        let trigger_sql = format!(
            "CREATE TRIGGER refuse BEFORE DELETE ON {DEFAULT_KV_TABLE_NAME} WHEN OLD.key = 'key_50' \
			 BEGIN SELECT RAISE(ABORT, 'refused'); END;"
        );
        store.run_on_connection(move |conn| conn.execute_batch(&trigger_sql).unwrap());

        {
            let _blocker = BlockWorker::new(&store);
            for key in &keys {
                remove_lazily(&store, key).await;
            }
        }
        store.flush_for_test();
        assert_eq!(KVStore::list(&store, "test", "").await.unwrap().len(), 101);
        let lines = wait_for_logs(&logs, 1);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].starts_with("ERROR Gave up on 101 lazy removals")
                && lines[0].contains("Failed to delete key test//key_50: refused"),
            "{lines:?}"
        );

        // Another connection sees a write only once it is committed.
        write(&store, "key_0", 2).await;
        let other_connection =
            Connection::open(store.get_data_dir().join(DEFAULT_SQLITE_DB_FILE_NAME)).unwrap();
        let sql = format!("SELECT value FROM {DEFAULT_KV_TABLE_NAME} WHERE key = 'key_0'");
        let value: Vec<u8> = other_connection
            .query_row(&sql, [], |row| row.get(0))
            .unwrap();
        assert_eq!(value, vec![2]);

        store.run_on_connection(|conn| conn.execute_batch("DROP TRIGGER refuse").unwrap());
        {
            let _blocker = BlockWorker::new(&store);
            for key in &keys {
                remove_lazily(&store, key).await;
            }
        }
        store.flush_for_test();
        assert_eq!(
            KVStore::list(&store, "test", "").await.unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(logs.0.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn dropping_the_store_drops_waiting_removals_but_no_write() {
        let store = new_store();
        store.keep_data_dir_on_drop();
        let data_dir = store.get_data_dir();
        let _cleanup = TempDirGuard(data_dir.clone());
        write(&store, "removed", 1).await;
        write(&store, "rewritten", 1).await;

        let blocker = BlockWorker::new(&store);
        remove_lazily(&store, "removed").await;
        remove_lazily(&store, "rewritten").await;
        let new_write = KVStore::write(&store, "test", "", "new", vec![2]);
        let rewrite = KVStore::write(&store, "test", "", "rewritten", vec![2]);
        let is_closed = Arc::clone(&store.is_closed);
        let drop_thread = std::thread::spawn(move || drop(store));
        wait_until("store drop sets is_closed", || {
            is_closed.load(Ordering::Acquire)
        });
        drop(blocker);

        promptly(new_write).await;
        promptly(rewrite).await;
        drop_thread.join().unwrap();

        let reopened = SqliteStore::new(data_dir, None, None).unwrap();
        reopened.keep_data_dir_on_drop();
        assert_eq!(read(&reopened, "new").await, Some(2));
        assert_eq!(read(&reopened, "rewritten").await, Some(2));
        assert_eq!(read(&reopened, "removed").await, Some(1));
    }

    #[tokio::test]
    async fn a_dropped_store_removes_nothing_the_next_one_wrote() {
        let (store, logs) = new_logged_store();
        store.keep_data_dir_on_drop();
        let data_dir = store.get_data_dir();
        let _cleanup = TempDirGuard(data_dir.clone());
        write(&store, "key", 1).await;

        let blocker = BlockWorker::new(&store);
        remove_lazily(&store, "key").await;
        let is_closed = Arc::clone(&store.is_closed);
        let drop_thread = std::thread::spawn(move || drop(store));
        wait_until("store drop sets is_closed", || {
            is_closed.load(Ordering::Acquire)
        });
        drop(blocker);
        drop_thread.join().unwrap();

        let next_store = SqliteStore::new(data_dir, None, None).unwrap();
        next_store.keep_data_dir_on_drop();
        write(&next_store, "key", 2).await;
        assert_eq!(read(&next_store, "key").await, Some(2));
        assert_eq!(
            wait_for_logs(&logs, 1),
            ["DEBUG Dropped 1 lazy removals with the store"]
        );
    }

    #[tokio::test]
    async fn a_worker_panic_fails_reads_writes_and_lazy_removals_with_broken_pipe() {
        let (store, logs) = new_logged_store();
        write(&store, "key", 1).await;
        // Stands in for a failed ROLLBACK, which cannot be forced through sqlite-thin.
        store.run_on_connection(|conn| conn.execute_batch("BEGIN").unwrap());

        remove_lazily(&store, "key").await;
        let lines = wait_for_logs(&logs, 1);
        assert!(
            lines[0].starts_with("ERROR A batch of 1 lazy removals left a transaction open")
                && lines[0].contains("Failed to start transaction"),
            "{lines:?}"
        );

        let write_err = tokio::time::timeout(
            DEADLINE,
            KVStore::write(&store, "test", "", "other", vec![2]),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert_eq!(write_err.kind(), io::ErrorKind::BrokenPipe);

        let read_err = tokio::time::timeout(DEADLINE, KVStore::read(&store, "test", "", "key"))
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(read_err.kind(), io::ErrorKind::BrokenPipe);

        let remove_err =
            tokio::time::timeout(DEADLINE, KVStore::remove(&store, "test", "", "key", false))
                .await
                .unwrap()
                .unwrap_err();
        assert_eq!(remove_err.kind(), io::ErrorKind::BrokenPipe);

        let lazy_err =
            tokio::time::timeout(DEADLINE, KVStore::remove(&store, "test", "", "key", true))
                .await
                .unwrap()
                .unwrap_err();
        assert_eq!(lazy_err.kind(), io::ErrorKind::BrokenPipe);

        let list_err = tokio::time::timeout(DEADLINE, KVStore::list(&store, "test", ""))
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(list_err.kind(), io::ErrorKind::BrokenPipe);

        let page_err = tokio::time::timeout(
            DEADLINE,
            PaginatedKVStore::list_paginated(&store, "test", "", None),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert_eq!(page_err.kind(), io::ErrorKind::BrokenPipe);

        let all_err = tokio::time::timeout(DEADLINE, MigratableKVStore::list_all_keys(&store))
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(all_err.kind(), io::ErrorKind::BrokenPipe);

        drop(store);
        let all_lines = logs.0.lock().unwrap().clone();
        assert!(
            all_lines.iter().any(|line| line
                .starts_with("ERROR SQLite store worker thread panicked: Transaction left open")),
            "{all_lines:?}"
        );
    }

    #[tokio::test]
    async fn dropping_the_store_waits_for_lazy_batch_in_transaction_before_closing_wal() {
        let store = new_store();
        store.keep_data_dir_on_drop();
        let data_dir = store.get_data_dir();
        let _cleanup = TempDirGuard(data_dir.clone());
        write(&store, "key", 1).await;

        let db_path = data_dir.join(DEFAULT_SQLITE_DB_FILE_NAME);
        let wal_path = data_dir.join(format!("{DEFAULT_SQLITE_DB_FILE_NAME}-wal"));
        let shm_path = data_dir.join(format!("{DEFAULT_SQLITE_DB_FILE_NAME}-shm"));
        assert!(wal_path.exists());
        assert!(shm_path.exists());

        let competing_connection = Connection::open(&db_path).unwrap();
        competing_connection
            .execute_batch("BEGIN IMMEDIATE")
            .unwrap();

        remove_lazily(&store, "key").await;
        // Let the worker dequeue the lazy removal and enter SQLite's busy handler before drop.
        std::thread::sleep(Duration::from_millis(50));

        let (dropped_tx, dropped_rx) = std_mpsc::channel();
        std::thread::spawn(move || {
            drop(store);
            dropped_tx.send(()).unwrap();
        });
        assert_eq!(
            dropped_rx.recv_timeout(Duration::from_millis(100)),
            Err(std_mpsc::RecvTimeoutError::Timeout)
        );

        drop(competing_connection);
        dropped_rx.recv_timeout(DEADLINE).unwrap();

        assert!(db_path.exists());
        assert!(!wal_path.exists());
        assert!(!shm_path.exists());
    }

    /// Lets LDK's synchronous persister use the store.
    struct Blocking {
        store: SqliteStore,
        runtime: tokio::runtime::Runtime,
    }

    impl Blocking {
        fn new(store: SqliteStore) -> Self {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            Self { store, runtime }
        }

        fn wait_for<T>(&self, call: impl Future<Output = T>) -> T {
            self.runtime.block_on(call)
        }
    }

    impl KVStoreSync for Blocking {
        fn read(&self, primary: &str, secondary: &str, key: &str) -> io::Result<Vec<u8>> {
            self.wait_for(KVStore::read(&self.store, primary, secondary, key))
        }
        fn write(&self, primary: &str, secondary: &str, key: &str, buf: Vec<u8>) -> io::Result<()> {
            self.wait_for(KVStore::write(&self.store, primary, secondary, key, buf))
        }
        fn remove(&self, primary: &str, secondary: &str, key: &str, lazy: bool) -> io::Result<()> {
            self.wait_for(KVStore::remove(&self.store, primary, secondary, key, lazy))
        }
        fn list(&self, primary: &str, secondary: &str) -> io::Result<Vec<String>> {
            self.wait_for(KVStore::list(&self.store, primary, secondary))
        }
    }

    /// Opens the store as a crash would leave it at every commit and in the middle of each.
    #[test]
    fn a_crash_at_any_point_leaves_the_latest_monitor() {
        const MAX_PENDING_UPDATES: u64 = 10;
        const UPDATES: u64 = 15;

        let chanmon_cfgs = create_chanmon_cfgs(2);
        let blocking = Arc::new(Blocking::new(new_store()));
        let store = &blocking.store;
        // Has the log keep every commit.
        store.run_on_connection(|conn| {
            conn.query_row("PRAGMA wal_autocheckpoint=0", [], |_| Ok(()))
                .unwrap();
        });
        let new_persister = |store: &Arc<Blocking>| {
            MonitorUpdatingPersister::new(
                Arc::clone(store),
                &chanmon_cfgs[0].logger,
                MAX_PENDING_UPDATES,
                &chanmon_cfgs[0].keys_manager,
                &chanmon_cfgs[0].keys_manager,
                &chanmon_cfgs[0].tx_broadcaster,
                &chanmon_cfgs[0].fee_estimator,
            )
        };
        let persister = new_persister(&blocking);
        let mut node_cfgs = create_node_cfgs(2, &chanmon_cfgs);
        node_cfgs[0].chain_monitor = TestChainMonitor::new(
            Some(&chanmon_cfgs[0].chain_source),
            &chanmon_cfgs[0].tx_broadcaster,
            &chanmon_cfgs[0].logger,
            &chanmon_cfgs[0].fee_estimator,
            &persister,
            &chanmon_cfgs[0].keys_manager,
        );
        let node_chanmgrs = create_node_chanmgrs(2, &node_cfgs, &[None, None]);
        let nodes = create_network(2, &node_cfgs, &node_chanmgrs);
        create_announced_chan_between_nodes(&nodes, 0, 1);
        for _ in 0..3 {
            send_payment(&nodes[0], &[&nodes[1]], 1_000_000);
        }
        store.flush_for_test();

        let data_dir = store.get_data_dir();
        let database = fs::read(data_dir.join(DEFAULT_SQLITE_DB_FILE_NAME)).unwrap();
        let wal = read_wal(&data_dir);
        let commits = commit_ends(&wal);
        let crashes = commits
            .windows(2)
            .flat_map(|ends| [(ends[0] + ends[1]) / 2, ends[1]])
            .collect::<Vec<_>>();
        // The update that each crash leaves the monitor at, with the number of stale updates beside it.
        let mut found = Vec::new();
        for crash in crashes {
            let crashed_dir = random_storage_path();
            fs::create_dir_all(&crashed_dir).unwrap();
            fs::write(crashed_dir.join(DEFAULT_SQLITE_DB_FILE_NAME), &database).unwrap();
            let wal_name = format!("{DEFAULT_SQLITE_DB_FILE_NAME}-wal");
            fs::write(crashed_dir.join(wal_name), &wal[..crash]).unwrap();

            let crashed = Arc::new(Blocking::new(
                SqliteStore::new(crashed_dir, None, None).unwrap(),
            ));
            let monitors = new_persister(&crashed)
                .read_all_channel_monitors_with_updates()
                .unwrap();
            let Some((_, monitor)) = monitors.first() else {
                assert!(found.is_empty(), "the monitor is gone after {found:?}");
                continue;
            };
            let latest_update = monitor.get_latest_update_id();
            let updates = crashed
                .list(
                    CHANNEL_MONITOR_UPDATE_PERSISTENCE_PRIMARY_NAMESPACE,
                    &monitor.persistence_key().to_string(),
                )
                .unwrap();
            let needed = latest_update % MAX_PENDING_UPDATES;
            found.push((latest_update, updates.len() as u64 - needed));
        }

        assert!(
            found.is_sorted_by_key(|(latest_update, _)| latest_update),
            "{found:?}"
        );
        // The full monitor is there before any update it replaces goes.
        assert!(
            found.contains(&(MAX_PENDING_UPDATES, MAX_PENDING_UPDATES - 1)),
            "{found:?}"
        );
        assert_eq!(found.last(), Some(&(UPDATES, 0)), "{found:?}");
    }

    #[tokio::test]
    async fn write_batch_validates_empty_oversized_and_duplicates() {
        let store = SqliteStore::new(random_storage_path(), None, None).unwrap();
        BatchKVStore::write_batch(&store, Vec::new()).await.unwrap();

        let oversized: Vec<BatchOp> = (0..=crate::io::MAX_BATCH_OPS)
            .map(|i| BatchOp::Put {
                primary_namespace: "ns".to_string(),
                secondary_namespace: String::new(),
                key: format!("k{i}"),
                buf: vec![1],
            })
            .collect();
        let err = BatchKVStore::write_batch(&store, oversized)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        let dup = vec![
            BatchOp::Put {
                primary_namespace: "ns".to_string(),
                secondary_namespace: String::new(),
                key: "same".to_string(),
                buf: vec![1],
            },
            BatchOp::Remove {
                primary_namespace: "ns".to_string(),
                secondary_namespace: String::new(),
                key: "same".to_string(),
            },
        ];
        let err = BatchKVStore::write_batch(&store, dup).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(KVStore::list(&store, "ns", "").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn write_batch_rolls_back_atomically_on_sql_error() {
        let store = SqliteStore::new(random_storage_path(), None, None).unwrap();
        KVStore::write(&store, "ns", "", "existing", vec![9])
            .await
            .unwrap();
        store.run_on_connection(|conn| {
            conn.execute_batch(&format!(
                "CREATE TRIGGER fail_boom BEFORE INSERT ON {DEFAULT_KV_TABLE_NAME} \
                 WHEN NEW.key = 'boom' \
                 BEGIN SELECT RAISE(ABORT, 'injected boom'); END;"
            ))
            .unwrap();
        });

        let err = BatchKVStore::write_batch(
            &store,
            vec![
                BatchOp::Put {
                    primary_namespace: "ns".to_string(),
                    secondary_namespace: String::new(),
                    key: "first".to_string(),
                    buf: vec![1],
                },
                BatchOp::Remove {
                    primary_namespace: "ns".to_string(),
                    secondary_namespace: String::new(),
                    key: "existing".to_string(),
                },
                BatchOp::Put {
                    primary_namespace: "ns".to_string(),
                    secondary_namespace: String::new(),
                    key: "boom".to_string(),
                    buf: vec![2],
                },
            ],
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Other);
        assert_eq!(
            KVStore::read(&store, "ns", "", "first")
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            KVStore::read(&store, "ns", "", "existing").await.unwrap(),
            vec![9]
        );
        assert!(store.run_on_connection(|conn| conn.is_autocommit()));

        // Subsequent writes still commit cleanly.
        KVStore::write(&store, "ns", "", "after", vec![7])
            .await
            .unwrap();
        assert_eq!(
            KVStore::read(&store, "ns", "", "after").await.unwrap(),
            vec![7]
        );
    }

    #[tokio::test]
    async fn write_batch_preserves_caller_order_and_handles_absent_remove() {
        let store = SqliteStore::new(random_storage_path(), None, None).unwrap();
        BatchKVStore::write_batch(
            &store,
            vec![
                BatchOp::Put {
                    primary_namespace: "ns".to_string(),
                    secondary_namespace: String::new(),
                    key: "z_first".to_string(),
                    buf: vec![1],
                },
                BatchOp::Remove {
                    primary_namespace: "ns".to_string(),
                    secondary_namespace: String::new(),
                    key: "never_existed".to_string(),
                },
                BatchOp::Put {
                    primary_namespace: "ns".to_string(),
                    secondary_namespace: String::new(),
                    key: "a_second".to_string(),
                    buf: vec![2],
                },
                BatchOp::Put {
                    primary_namespace: "ns".to_string(),
                    secondary_namespace: String::new(),
                    key: "m_third".to_string(),
                    buf: vec![3],
                },
            ],
        )
        .await
        .unwrap();

        let page = PaginatedKVStore::list_paginated(&store, "ns", "", None)
            .await
            .unwrap();
        assert_eq!(page.keys, vec!["m_third", "a_second", "z_first"]);

        // Updating `z_first` keeps its original creation sort_order.
        BatchKVStore::write_batch(
            &store,
            vec![BatchOp::Put {
                primary_namespace: "ns".to_string(),
                secondary_namespace: String::new(),
                key: "z_first".to_string(),
                buf: vec![10],
            }],
        )
        .await
        .unwrap();
        let page = PaginatedKVStore::list_paginated(&store, "ns", "", None)
            .await
            .unwrap();
        assert_eq!(page.keys, vec!["m_third", "a_second", "z_first"]);
        assert_eq!(
            KVStore::read(&store, "ns", "", "z_first").await.unwrap(),
            vec![10]
        );
    }

    #[tokio::test]
    async fn write_batch_stops_lazy_coalescing_and_drains_on_drop() {
        let store = SqliteStore::new(random_storage_path(), None, None).unwrap();
        store.keep_data_dir_on_drop();
        let data_dir = store.get_data_dir();
        let _cleanup = TempDirGuard(data_dir.clone());

        KVStore::write(&store, "ns", "", "k", vec![1])
            .await
            .unwrap();
        let blocker = BlockWorker::new(&store);
        KVStore::remove(&store, "ns", "", "k", true).await.unwrap();
        let batch_fut = BatchKVStore::write_batch(
            &store,
            vec![
                BatchOp::Put {
                    primary_namespace: "ns".to_string(),
                    secondary_namespace: String::new(),
                    key: "k".to_string(),
                    buf: vec![2],
                },
                BatchOp::Put {
                    primary_namespace: "ns".to_string(),
                    secondary_namespace: String::new(),
                    key: "k2".to_string(),
                    buf: vec![3],
                },
            ],
        );
        let drop_thread = std::thread::spawn(move || drop(store));
        std::thread::sleep(Duration::from_millis(30));
        drop(blocker);
        drop_thread.join().unwrap();
        batch_fut.await.unwrap();

        let reopened = SqliteStore::new(data_dir, None, None).unwrap();
        reopened.keep_data_dir_on_drop();
        assert_eq!(
            KVStore::read(&reopened, "ns", "", "k").await.unwrap(),
            vec![2]
        );
        assert_eq!(
            KVStore::read(&reopened, "ns", "", "k2").await.unwrap(),
            vec![3]
        );
    }
}

#[cfg(ldk_bench)]
/// Benches
pub mod bench {
    use criterion::Criterion;

    /// Bench!
    pub fn bench_sends(bench: &mut Criterion) {
        let store_a = super::SqliteStore::new("bench_sqlite_store_a".into(), None, None).unwrap();
        let store_b = super::SqliteStore::new("bench_sqlite_store_b".into(), None, None).unwrap();
        lightning::ln::channelmanager::bench::bench_two_sends(
            bench,
            "bench_sqlite_persisted_sends",
            store_a,
            store_b,
        );
    }
}
