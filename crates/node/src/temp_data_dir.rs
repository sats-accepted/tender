//! A data dir of a test's own, for the tests that read and write one.

use crate::DataDir;

/// A data dir under the system's temp dir, named for its test and removed when dropped.
pub(crate) struct TempDataDir(pub(crate) DataDir);

impl TempDataDir {
    pub(crate) fn new(test: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("wallet-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Self(dir.display().to_string().parse().unwrap())
    }
}

impl Drop for TempDataDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.0.as_ref());
    }
}
