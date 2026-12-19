//! Spec 01, The data dir: one wallet at a time on a data dir.

use std::fs::{DirBuilder, File, TryLockError};
use std::io;
use std::os::unix::fs::DirBuilderExt;

use crate::NetworkDir;

/// The file whose lock makes a wallet the data dir's only one; beside LDK Node's local store.
pub(crate) const LOCK_FILE: &str = "wallet.lock";

#[derive(Debug, thiserror::Error)]
pub enum LockError {
    #[error("creating the data dir {data_dir}")]
    CreateDataDir {
        data_dir: NetworkDir,
        #[source]
        source: io::Error,
    },
    #[error("the data dir is in use: {path} is locked")]
    InUse { path: String },
    #[error("locking {path}")]
    Lock {
        path: String,
        #[source]
        source: io::Error,
    },
    #[error("opening the lock file {path}")]
    OpenLockFile {
        path: String,
        #[source]
        source: io::Error,
    },
}

/// Locks the data dir, creating it 0700 if it is missing; blocking. The lock lasts as long as
/// the file is open.
pub(crate) fn locked(data_dir: &NetworkDir) -> Result<File, LockError> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(data_dir.as_ref())
        .map_err(|source| LockError::CreateDataDir {
            data_dir: data_dir.clone(),
            source,
        })?;
    let path = data_dir.file(LOCK_FILE).display().to_string();
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|source| LockError::OpenLockFile {
            path: path.clone(),
            source,
        })?;
    match file.try_lock() {
        Err(TryLockError::Error(source)) => Err(LockError::Lock { path, source }),
        Err(TryLockError::WouldBlock) => Err(LockError::InUse { path }),
        Ok(()) => Ok(file),
    }
}
