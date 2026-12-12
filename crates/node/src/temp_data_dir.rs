//! Spec 01, The data dir: one of a test's own, for the tests that read and write one.

use crate::DataDir;

/// A data dir under the system's temp dir, named for its test and removed when dropped.
pub(crate) struct TempDataDir(pub(crate) DataDir);

impl TempDataDir {
    pub(crate) fn new(test: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("tender-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Self(dir.display().to_string().parse().unwrap())
    }
}

impl Drop for TempDataDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.0.as_ref());
    }
}

impl TempDataDir {
    /// A data dir of the test's own as the lock leaves it, made, with the wallet's store open
    /// in it.
    pub(crate) fn with_store(test: &str) -> (Self, crate::store::Store) {
        let dir = Self::new(test);
        std::fs::create_dir_all(dir.0.as_ref()).unwrap();
        let store = crate::store::Store::open(&dir.0).unwrap();
        (dir, store)
    }
}
