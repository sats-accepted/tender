//! Spec 01, Invoices and sends: the wallet's own records in the data dir, each one file in a
//! directory of its kind, written whole or not at all.

use std::fs::{self, DirBuilder, File};
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::DirBuilderExt;

use crate::DataDir;

/// The extension of a record being written, renamed away once whole.
const PARTIAL: &str = "partial";

/// Removes what a crash left of records being written in each of `dirs`; blocking.
pub(crate) fn sweep(data_dir: &DataDir, dirs: &[&str]) -> io::Result<()> {
    dirs.iter().try_for_each(|dir| {
        let entries = match fs::read_dir(data_dir.file(dir)) {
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
    })
}

/// Writes `text` as the record `name` in `dir`, so it survives a crash once this returns;
/// blocking.
pub(crate) fn write(data_dir: &DataDir, dir: &str, name: &str, text: &str) -> io::Result<()> {
    let dir = data_dir.file(dir);
    if !dir.exists() {
        DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
        File::open(data_dir.as_ref())?.sync_all()?;
    }
    let path = dir.join(name);
    let partial = path.with_extension(PARTIAL);
    let mut file = File::create(&partial)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    fs::rename(&partial, &path)?;
    File::open(&dir)?.sync_all()
}

/// Removes the record `name` in `dir`, if there is one, so it stays gone after a crash once
/// this returns; blocking.
pub(crate) fn remove(data_dir: &DataDir, dir: &str, name: &str) -> io::Result<()> {
    let dir = data_dir.file(dir);
    match fs::remove_file(dir.join(name)) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        removed => {
            removed?;
            File::open(&dir)?.sync_all()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::temp_data_dir::TempDataDir;

    #[test]
    fn a_record_reads_back_whole_and_a_partial_one_is_swept() {
        let dir = TempDataDir::new("records");
        write(&dir.0, "kind", "a", "text").unwrap();
        assert_eq!(
            fs::read_to_string(dir.0.file("kind").join("a")).unwrap(),
            "text"
        );
        fs::write(dir.0.file("kind").join("b.partial"), "half").unwrap();
        sweep(&dir.0, &["kind", "absent"]).unwrap();
        assert!(!dir.0.file("kind").join("b.partial").exists());
        assert!(dir.0.file("kind").join("a").exists());
    }

    #[test]
    fn a_removed_record_is_gone_and_removing_none_is_no_error() {
        let dir = TempDataDir::new("records-remove");
        write(&dir.0, "kind", "a", "text").unwrap();
        remove(&dir.0, "kind", "a").unwrap();
        assert!(!dir.0.file("kind").join("a").exists());
        remove(&dir.0, "kind", "a").unwrap();
    }
}
