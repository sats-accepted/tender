//! Spec 02, Creating a wallet and Show-seed: the daemon binary's commands on the mnemonic, at
//! the terminal.

use std::fmt::Write as _;
use std::io::{self, IsTerminal, StdoutLock, Write};

use wallet_node::{DataDir, Mnemonic};

use crate::DaemonError;

/// Where the words may be written: standard output, only if it is a terminal.
pub enum Out<W> {
    NotTerminal,
    Terminal(W),
}

/// Standard output, as the words may use it.
pub fn stdout() -> Out<StdoutLock<'static>> {
    let stdout = io::stdout().lock();
    if stdout.is_terminal() {
        Out::Terminal(stdout)
    } else {
        Out::NotTerminal
    }
}

/// The words, numbered from 1, one to a line.
fn numbered<'a>(words: impl Iterator<Item = &'a str>) -> String {
    words
        .enumerate()
        .fold(String::new(), |mut shown, (index, word)| {
            // Writing to a String cannot fail.
            let _ = writeln!(shown, "{:>2}. {word}", index + 1);
            shown
        })
}

fn show(mnemonic: &Mnemonic, mut out: impl Write) -> io::Result<()> {
    out.write_all(numbered(mnemonic.words()).as_bytes())
        .and_then(|()| out.flush())
}

/// Creates a wallet in `data_dir`, and shows its words if `out` is a terminal.
pub fn init(data_dir: &DataDir, out: Out<impl Write>) -> Result<(), DaemonError> {
    let mnemonic = Mnemonic::create(data_dir).map_err(DaemonError::Create)?;
    match out {
        Out::NotTerminal => {
            eprintln!(
                "walletd: created a wallet in {data_dir}; run `walletd show-seed` on a terminal to see its words"
            );
            Ok(())
        }
        Out::Terminal(out) => {
            eprintln!("walletd: created a wallet in {data_dir}. Write these words down, in order:");
            show(&mnemonic, out).map_err(|source| DaemonError::ShowCreated {
                data_dir: data_dir.clone(),
                source,
            })
        }
    }
}

/// Shows the words of the wallet in `data_dir`, refusing before it reads them unless `out` is a
/// terminal.
pub fn show_seed(data_dir: &DataDir, out: Out<impl Write>) -> Result<(), DaemonError> {
    let Out::Terminal(out) = out else {
        return Err(DaemonError::NotTerminal);
    };
    let mnemonic = Mnemonic::read(data_dir).map_err(DaemonError::Read)?;
    show(&mnemonic, out).map_err(|source| DaemonError::Show {
        data_dir: data_dir.clone(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use wallet_node::ReadMnemonicError;

    use super::*;

    /// A data dir of the test's own, removed when dropped.
    struct Dir(DataDir);

    impl Dir {
        fn new(test: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("walletd-{test}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            Self(dir.display().to_string().parse().unwrap())
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(self.0.as_ref());
        }
    }

    #[test]
    fn the_words_are_numbered_from_one_a_line_each() {
        let words = ["abandon"; 11].into_iter().chain(["about"]);
        let shown = numbered(words);
        assert!(shown.starts_with(" 1. abandon\n 2. abandon\n"));
        assert!(shown.ends_with("11. abandon\n12. about\n"));
    }

    #[test]
    #[expect(clippy::manual_assert_eq, reason = "assert_eq! would print the words")]
    fn init_on_a_terminal_shows_the_words_it_wrote() {
        let dir = Dir::new("init-terminal");
        let mut shown = Vec::new();
        init(&dir.0, Out::Terminal(&mut shown)).unwrap();
        let read = Mnemonic::read(&dir.0).unwrap();
        assert!(shown == numbered(read.words()).into_bytes());
    }

    #[test]
    fn init_elsewhere_writes_the_mnemonic_and_shows_no_word() {
        let dir = Dir::new("init-not-terminal");
        init(&dir.0, Out::<Vec<u8>>::NotTerminal).unwrap();
        assert!(Mnemonic::read(&dir.0).is_ok());
    }

    #[test]
    #[expect(clippy::manual_assert_eq, reason = "assert_eq! would print the words")]
    fn show_seed_on_a_terminal_shows_the_words() {
        let dir = Dir::new("show-seed-terminal");
        let created = Mnemonic::create(&dir.0).unwrap();
        let mut shown = Vec::new();
        show_seed(&dir.0, Out::Terminal(&mut shown)).unwrap();
        assert!(shown == numbered(created.words()).into_bytes());
    }

    #[test]
    fn show_seed_elsewhere_is_refused_before_the_mnemonic_is_read() {
        let dir = Dir::new("show-seed-not-terminal");
        assert!(matches!(
            show_seed(&dir.0, Out::<Vec<u8>>::NotTerminal),
            Err(DaemonError::NotTerminal)
        ));
    }

    #[test]
    fn show_seed_names_a_data_dir_with_no_wallet() {
        let dir = Dir::new("show-seed-missing");
        assert!(matches!(
            show_seed(&dir.0, Out::Terminal(Vec::new())),
            Err(DaemonError::Read(ReadMnemonicError::Missing { .. }))
        ));
    }
}
