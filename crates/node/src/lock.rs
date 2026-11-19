//! Spec 01, The data dir: one wallet at a time on a data dir.

use std::fs::{DirBuilder, File, TryLockError};
use std::os::unix::fs::DirBuilderExt;

use crate::{DataDir, StartError};

/// The file whose lock makes a wallet the data dir's only one; beside the wallet's records.
pub(crate) const LOCK_FILE: &str = "wallet.lock";

/// Locks the data dir, creating it 0700 if it is missing; blocking. The lock lasts as long as
/// the file is open.
pub(crate) fn locked(data_dir: &DataDir) -> Result<File, StartError> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(data_dir.as_ref())
        .map_err(|source| StartError::CreateDataDir {
            data_dir: data_dir.clone(),
            source,
        })?;
    let path = data_dir.file(LOCK_FILE).display().to_string();
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|source| StartError::OpenLockFile {
            path: path.clone(),
            source,
        })?;
    match file.try_lock() {
        Err(TryLockError::Error(source)) => Err(StartError::Lock { path, source }),
        Err(TryLockError::WouldBlock) => Err(StartError::InUse { path }),
        Ok(()) => Ok(file),
    }
}
