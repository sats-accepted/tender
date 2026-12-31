//! Spec 01, The data dir: one wallet at a time on a data dir.

use std::fs::{self, DirBuilder, File, TryLockError};
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{self, Path, PathBuf};

use crate::NetworkDir;

/// The file whose lock makes a wallet the data dir's only one; beside LDK Node's local store.
pub(crate) const LOCK_FILE: &str = "wallet.lock";

/// Held for writing while a test spawns a child, which shares every lock open in this process
/// until its exec has closed them; [`locked`] waits for it.
#[cfg(test)]
pub(crate) static SPAWNING: std::sync::RwLock<()> = std::sync::RwLock::new(());

#[derive(Debug, thiserror::Error)]
pub enum LockError {
    #[error("resolving the data dir {data_dir} against the working directory")]
    Absolute {
        data_dir: NetworkDir,
        #[source]
        source: io::Error,
    },
    #[error("resolving the data dir {} to its canonical path", .path.display())]
    Canonicalize {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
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
    /// LDK Node takes its storage dir as a string, which would change a path that is not UTF-8.
    #[error("the data dir's path {} is not UTF-8", .path.display())]
    NotUtf8 { path: PathBuf },
    #[error("opening the lock file {path}")]
    OpenLockFile {
        path: String,
        #[source]
        source: io::Error,
    },
}

/// A locked data dir, at the canonical path every store under the lock is opened through.
#[derive(Debug)]
pub(crate) struct Locked {
    pub(crate) dir: NetworkDir,
    /// The lock lasts until this is dropped (or forgotten to hold it for the process lifetime).
    pub(crate) file: LockFile,
}

/// Holds `wallet.lock` open and releases `flock(2)` explicitly on drop so a parallel `fork(2)`
/// cannot keep the open file description locked past drop while waiting to `exec(2)`.
#[derive(Debug)]
pub(crate) struct LockFile(File);

impl Drop for LockFile {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Refuses `path` unless it is UTF-8.
fn utf8(path: PathBuf) -> Result<PathBuf, LockError> {
    match path.to_str() {
        Some(_) => Ok(path),
        None => Err(LockError::NotUtf8 { path }),
    }
}

/// Locks the data dir, creating it 0700 if it is missing; blocking. A relative data dir is
/// resolved against the working directory once, then canonicalized once, so the lock and every
/// later open name one directory whatever the working directory or a link on the path becomes.
pub(crate) fn locked(data_dir: &NetworkDir) -> Result<Locked, LockError> {
    #[cfg(test)]
    let _spawned = SPAWNING
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let absolute = path::absolute(data_dir).map_err(|source| LockError::Absolute {
        data_dir: data_dir.clone(),
        source,
    })?;
    let absolute = data_dir.at(utf8(absolute)?);
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&absolute)
        .map_err(|source| LockError::CreateDataDir {
            data_dir: absolute.clone(),
            source,
        })?;
    let canonical = fs::canonicalize(&absolute).map_err(|source| LockError::Canonicalize {
        path: Path::to_path_buf(absolute.as_ref()),
        source,
    })?;
    let dir = data_dir.at(utf8(canonical)?);
    let path = dir.file(LOCK_FILE).display().to_string();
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
        Ok(()) => Ok(Locked {
            dir,
            file: LockFile(file),
        }),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use crate::{DataDir, Network};

    use super::*;

    #[test]
    fn dropping_a_lock_releases_it_even_while_a_duplicate_fd_is_open() {
        let root = std::env::temp_dir().join(format!(
            "tender-lock-dup-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&root);
        let data_dir: DataDir = root.display().to_string().parse().unwrap();
        let dir = data_dir.network_dir(Network::Regtest);

        let held = locked(&dir).unwrap();
        let duplicate = held.file.0.try_clone().unwrap();
        drop(held);

        let reacquired = locked(&dir);
        drop(duplicate);
        let _ = fs::remove_dir_all(PathBuf::from(data_dir.as_ref()));

        assert!(reacquired.is_ok(), "{reacquired:?}");
    }
}
