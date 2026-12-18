//! Spec 02, Creating a wallet: init and restore, and Show-seed: the daemon binary's commands on
//! the mnemonic, at the terminal.

use std::fmt::Write as _;
use std::io::{self, IsTerminal, Read, StdoutLock, Write};
use std::mem;

use futures_util::future::select_all;
use rustix::termios::{self, LocalModes, OptionalActions, Termios};
use tender_node::{Mnemonic, NetworkDir};
use tokio::signal::unix::{SignalKind, signal};
use zeroize::Zeroizing;

use crate::DaemonError;

/// The most bytes read from standard input as a phrase; 24 words take under 300 bytes.
const MAX_PHRASE: usize = 1024;
/// Buffer capacity for `numbered`; 24 longest English BIP39 words take 312 bytes.
const MAX_SHOWN: usize = 512;

/// Unbuffered read from fd 0, bypassing `std::io::Stdin`'s unzeroed internal buffer.
struct RawStdin;

impl Read for RawStdin {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        rustix::io::read(io::stdin(), buf).map_err(io::Error::from)
    }
}

/// Reads up to [`MAX_PHRASE`] bytes from `reader`, stopping after `\n` when `one_line` is true,
/// into a preallocated zeroized buffer that never reallocates.
fn read_phrase(mut reader: impl Read, one_line: bool) -> io::Result<Zeroizing<String>> {
    let mut raw = Zeroizing::new(Vec::with_capacity(MAX_PHRASE));
    let mut byte = Zeroizing::new([0_u8; 1]);
    while raw.len() < MAX_PHRASE {
        match reader.read(&mut *byte) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
            Ok(0) => break,
            Ok(_) => {
                let [b] = *byte;
                raw.push(b);
                if one_line && b == b'\n' {
                    break;
                }
            }
        }
    }
    match String::from_utf8(mem::take(&mut *raw)) {
        Err(error) => {
            let utf8 = error.utf8_error();
            drop(Zeroizing::new(error.into_bytes()));
            Err(io::Error::new(io::ErrorKind::InvalidData, utf8))
        }
        Ok(phrase) => Ok(Zeroizing::new(phrase)),
    }
}

/// The signals whose default action would end the process during the read, echo off.
const ENDING: [(&str, SignalKind); 4] = [
    ("SIGHUP", SignalKind::hangup()),
    ("SIGINT", SignalKind::interrupt()),
    ("SIGQUIT", SignalKind::quit()),
    ("SIGTERM", SignalKind::terminate()),
];

/// Standard input's terminal, its echo off until dropped. Both changes discard pending input, as
/// getpass does, so neither typeahead nor the rest of a paste is left for the shell.
struct Unechoed(Termios);

impl Unechoed {
    fn new() -> io::Result<Self> {
        let stdin = io::stdin();
        let echoed = termios::tcgetattr(&stdin)?;
        let mut unechoed = echoed.clone();
        unechoed.local_modes.remove(LocalModes::ECHO);
        termios::tcsetattr(&stdin, OptionalActions::Flush, &unechoed)?;
        Ok(Self(echoed))
    }
}

impl Drop for Unechoed {
    fn drop(&mut self) {
        // Nothing is left to try if it fails.
        let _ = termios::tcsetattr(io::stdin(), OptionalActions::Flush, &self.0);
    }
}

/// A line from the terminal on standard input, unechoed; a signal that would end the process
/// ends the read instead, with the echo back on.
fn unechoed_line() -> Result<Zeroizing<String>, DaemonError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(DaemonError::Runtime)?;
    let context = runtime.enter();
    // Listened for before the echo goes off, so none leaves it off.
    let mut ending = ENDING
        .into_iter()
        .map(|(name, kind)| {
            signal(kind).map_err(|source| DaemonError::Listen {
                signal: name,
                source,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    eprint!("tenderd: the mnemonic's words, in order, then Enter: ");
    let unechoed = Unechoed::new().map_err(DaemonError::Echo)?;
    let reading = tokio::task::spawn_blocking(|| read_phrase(RawStdin, true));
    let read = runtime.block_on(async {
        let signalled = select_all(ending.iter_mut().map(|signal| Box::pin(signal.recv())));
        tokio::select! {
            read = reading => read.map_err(DaemonError::Reader)?.map_err(DaemonError::ReadPhrase),
            _ = signalled => Err(DaemonError::Interrupted),
        }
    });
    drop(unechoed);
    eprintln!();
    // The reader may still block on standard input; the process's end stops it.
    drop(context);
    runtime.shutdown_background();
    read
}

/// The phrase on standard input: a line, unechoed, from a terminal, or up to [`MAX_PHRASE`]
/// bytes of it otherwise.
pub fn phrase() -> Result<Zeroizing<String>, DaemonError> {
    if io::stdin().is_terminal() {
        unechoed_line()
    } else {
        read_phrase(RawStdin, false).map_err(DaemonError::ReadPhrase)
    }
}

/// Restores the wallet `phrase` names into `data_dir`.
pub fn restore(data_dir: &NetworkDir, phrase: &str) -> Result<(), DaemonError> {
    let mnemonic: Mnemonic = phrase.parse().map_err(DaemonError::Phrase)?;
    mnemonic.write(data_dir).map_err(DaemonError::Restore)?;
    eprintln!(
        "tenderd: restored the {} wallet in {data_dir}; its next start scans the chain for its funds",
        data_dir.network()
    );
    Ok(())
}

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

/// The words, numbered from 1, one to a line, in a preallocated zeroized buffer.
fn numbered<'a>(words: impl Iterator<Item = &'a str>) -> Zeroizing<String> {
    words.enumerate().fold(
        Zeroizing::new(String::with_capacity(MAX_SHOWN)),
        |mut shown, (index, word)| {
            // Writing to a String cannot fail.
            let _ = writeln!(shown, "{:>2}. {word}", index + 1);
            shown
        },
    )
}

fn show(mnemonic: &Mnemonic, mut out: impl Write) -> io::Result<()> {
    let shown = numbered(mnemonic.words());
    out.write_all(shown.as_bytes()).and_then(|()| out.flush())
}

/// Creates a wallet in `data_dir`, and shows its words if `out` is a terminal.
pub fn init(data_dir: &NetworkDir, out: Out<impl Write>) -> Result<(), DaemonError> {
    let mnemonic = Mnemonic::create(data_dir).map_err(DaemonError::Create)?;
    match out {
        Out::NotTerminal => {
            eprintln!(
                "tenderd: created a {} wallet in {data_dir}; run `tenderd show-seed` on a terminal to see its words",
                data_dir.network()
            );
            Ok(())
        }
        Out::Terminal(out) => {
            eprintln!(
                "tenderd: created a {} wallet in {data_dir}. Write these words down, in order:",
                data_dir.network()
            );
            show(&mnemonic, out).map_err(|source| DaemonError::ShowCreated {
                data_dir: data_dir.clone(),
                source,
            })
        }
    }
}

/// Shows the words of the wallet in `data_dir`, refusing before it reads them unless `out` is a
/// terminal.
pub fn show_seed(data_dir: &NetworkDir, out: Out<impl Write>) -> Result<(), DaemonError> {
    let Out::Terminal(out) = out else {
        return Err(DaemonError::NotTerminal);
    };
    let mnemonic = Mnemonic::read(data_dir).map_err(DaemonError::Read)?;
    eprintln!(
        "tenderd: the words of the {} wallet in {data_dir}:",
        data_dir.network()
    );
    show(&mnemonic, out).map_err(|source| DaemonError::Show {
        data_dir: data_dir.clone(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use tender_core::network::Network;
    use tender_node::{PhraseError, ReadMnemonicError, WriteMnemonicError};

    use super::*;

    /// Regtest's directory in a data dir of the test's own; the data dir is removed when
    /// dropped.
    struct Dir(NetworkDir, tender_node::DataDir);

    impl Dir {
        fn new(test: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("tenderd-{test}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let data_dir: tender_node::DataDir = dir.display().to_string().parse().unwrap();
            Self(data_dir.network_dir(Network::Regtest), data_dir)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(self.1.as_ref());
        }
    }

    #[test]
    fn the_words_are_numbered_from_one_a_line_each() {
        let words = ["abandon"; 11].into_iter().chain(["about"]);
        let shown = numbered(words);
        assert!(shown.starts_with(" 1. abandon\n 2. abandon\n"));
        assert!(shown.ends_with("11. abandon\n12. about\n"));
        assert_eq!(shown.capacity(), MAX_SHOWN);
        // 24 max-length (8-byte) BIP39 words fit without reallocating.
        let longest = numbered(["abstract"; 24].into_iter());
        assert_eq!(longest.capacity(), MAX_SHOWN);
    }

    #[test]
    fn read_phrase_bounds_reads_without_reallocating_and_rejects_bad_utf8() {
        let line = read_phrase(io::Cursor::new(b"first line\nsecond line\n"), true).unwrap();
        assert_eq!(line.as_str(), "first line\n");
        assert_eq!(line.capacity(), MAX_PHRASE);

        let oversized = vec![b'a'; MAX_PHRASE + 128];
        let piped = read_phrase(io::Cursor::new(&oversized), false).unwrap();
        assert_eq!(piped.len(), MAX_PHRASE);
        assert_eq!(piped.capacity(), MAX_PHRASE);

        let bad = read_phrase(io::Cursor::new([0xff, 0xfe]), false).unwrap_err();
        assert_eq!(bad.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    #[expect(clippy::manual_assert_eq, reason = "assert_eq! would print the words")]
    fn init_on_a_terminal_shows_the_words_it_wrote() {
        let dir = Dir::new("init-terminal");
        let mut shown = Vec::new();
        init(&dir.0, Out::Terminal(&mut shown)).unwrap();
        let read = Mnemonic::read(&dir.0).unwrap();
        assert!(shown == numbered(read.words()).as_bytes());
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
        assert!(shown == numbered(created.words()).as_bytes());
    }

    #[test]
    fn show_seed_elsewhere_is_refused_before_the_mnemonic_is_read() {
        let dir = Dir::new("show-seed-not-terminal");
        assert!(matches!(
            show_seed(&dir.0, Out::<Vec<u8>>::NotTerminal),
            Err(DaemonError::NotTerminal)
        ));
    }

    /// BIP39's first English test vector.
    const VECTOR: &str = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

    #[test]
    fn a_restore_writes_the_phrase_it_is_given() {
        let dir = Dir::new("restore");
        restore(&dir.0, &format!("{VECTOR}\n")).unwrap();
        let read = Mnemonic::read(&dir.0).unwrap();
        assert_eq!(read.words().collect::<Vec<_>>().join(" "), VECTOR);
    }

    #[test]
    fn a_restore_of_a_phrase_that_is_not_valid_writes_nothing() {
        let dir = Dir::new("restore-invalid");
        assert!(matches!(
            restore(&dir.0, &VECTOR.replace("about", "abandon")),
            Err(DaemonError::Phrase(PhraseError::Checksum))
        ));
        assert!(!std::path::Path::new(dir.0.as_ref()).exists());
    }

    #[test]
    fn a_restore_into_a_wallet_is_refused() {
        let dir = Dir::new("restore-exists");
        Mnemonic::create(&dir.0).unwrap();
        assert!(matches!(
            restore(&dir.0, VECTOR),
            Err(DaemonError::Restore(WriteMnemonicError::Exists { .. }))
        ));
    }

    #[test]
    fn show_seed_refuses_a_mnemonic_other_users_can_read() {
        use std::os::unix::fs::PermissionsExt;
        let dir = Dir::new("show-seed-unprotected");
        Mnemonic::create(&dir.0).unwrap();
        let file = std::path::Path::new(dir.0.as_ref()).join("mnemonic");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o440)).unwrap();
        let mut shown = Vec::new();
        assert!(matches!(
            show_seed(&dir.0, Out::Terminal(&mut shown)),
            Err(DaemonError::Read(ReadMnemonicError::Unprotected {
                mode: 0o440,
                ..
            }))
        ));
        assert_eq!(shown.len(), 0);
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
