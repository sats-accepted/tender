//! Spec 02, The mnemonic: the wallet's one secret, and its file in the data dir. Spec 05, Store
//! identity: the VSS `store_id` derived from it.

use std::fmt;
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::mem;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::str::FromStr;
use std::sync::OnceLock;

use tender_core::network::Network;
use tender_ldk_engine::bip39::{self, Language, WordCount};
use tender_ldk_engine::bitcoin::NetworkKind;
use tender_ldk_engine::bitcoin::bip32::{self, ChildNumber, Xpriv};
use tender_ldk_engine::bitcoin::hashes::hmac::{Hmac, HmacEngine};
use tender_ldk_engine::bitcoin::hashes::{Hash, HashEngine, sha256};
use tender_ldk_engine::bitcoin::hex::DisplayHex;
use tender_ldk_engine::bitcoin::secp256k1::Secp256k1;
use tender_ldk_engine::entropy::NodeEntropy;
use zeroize::{ZeroizeOnDrop, Zeroizing};

use crate::NetworkDir;
use crate::lock::{self, LOCK_FILE, LockError};

/// The mnemonic's file in the data dir.
pub(crate) const FILE: &str = "mnemonic";
/// Where the mnemonic is written before it is renamed to [`FILE`].
const TEMP: &str = "mnemonic.tmp";
/// LDK Node's raw seed file, which has no mnemonic.
const RAW_SEED: &str = "seed";
/// Maximum mnemonic file bytes read; a 24-word English phrase with newline is under 256 bytes.
const MAX_FILE: usize = 4096;
/// LDK Node's `VSS_HARDENED_CHILD_INDEX` (`src/io/vss_store.rs:79` at `1567da0`): its VSS keys
/// come from the private key at BIP32 `m/877'`.
const VSS_CHILD: ChildNumber = ChildNumber::Hardened { index: 877 };
/// What spec 05 hashes before the network's name.
const STORE_ID_TAG: &[u8] = b"tender-vss-store-id-v1:";

/// A BIP39 mnemonic in English. Its `Debug` shows no word or seed byte, it has no `Display`, and
/// both its phrase and lazily derived BIP39 seed are zeroized on drop.
pub struct Mnemonic {
    phrase: bip39::Mnemonic,
    // Boxed so moving a `Mnemonic` after `entropy()` moves only a pointer, not the seed bytes.
    seed: OnceLock<Box<Zeroizing<[u8; 64]>>>,
}

// Enforces at compile time that feature unification still enables `ZeroizeOnDrop` on `ldk-node`'s `bip39`.
const _: fn() = || {
    fn assert<T: ZeroizeOnDrop>() {}
    assert::<bip39::Mnemonic>();
    assert::<Zeroizing<[u8; 64]>>();
};
impl ZeroizeOnDrop for Mnemonic {}

impl Mnemonic {
    fn new(phrase: bip39::Mnemonic) -> Self {
        Self {
            phrase,
            seed: OnceLock::new(),
        }
    }
}

impl fmt::Debug for Mnemonic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Mnemonic(..)")
    }
}

/// Why raw entropy is not a BIP39 mnemonic; it never holds any entropy byte.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum EntropyError {
    /// Any `bip39::Error` other than an invalid bit count, which `from_entropy_in` never returns.
    #[error(transparent)]
    Bip39(bip39::Error),
    #[error("entropy is {bits} bits; BIP39 requires 128, 160, 192, 224 or 256")]
    BitCount { bits: usize },
}

/// Why a phrase is not a mnemonic; it never holds a word.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum PhraseError {
    /// `AmbiguousLanguages` or `BadEntropyBitCount`, which a parse in one language never returns.
    #[error(transparent)]
    Bip39(bip39::Error),
    #[error("its checksum does not match its words")]
    Checksum,
    #[error("word {position} is not in the BIP39 English word list")]
    UnknownWord { position: usize },
    #[error("it has {count} words; a mnemonic has 12, 15, 18, 21 or 24")]
    WordCount { count: usize },
}

/// A VSS `store_id` as spec 05 derives it: 64 lowercase hex characters. Not secret: the client
/// sends it with every request, and an HMAC's output shows nothing of its key.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VssStoreId(String);

impl VssStoreId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for VssStoreId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Why the mnemonic's seed gives no VSS `store_id`; it names no seed or key byte.
#[derive(Debug, thiserror::Error)]
pub enum VssStoreIdError {
    /// What `Xpriv::derive_priv` returned for `m/877'`. bitcoin 0.32.102 returns only
    /// `MaximumDepthExceeded` (`src/bip32.rs:650`); `:643-646` panics on an invalid `IL` or child.
    #[error("deriving the VSS store_id: deriving m/877' from the master key failed")]
    Derivation(#[source] bip32::Error),
    /// The seed's BIP32 master key is not a valid secret key, which LDK Node's
    /// `VssStoreBuilder` refuses too (`KeyDerivationFailed`).
    #[error("deriving the VSS store_id: the seed gives no BIP32 master key")]
    MasterKey(#[source] bip32::Error),
}

impl FromStr for Mnemonic {
    type Err = PhraseError;

    /// Words separated by any whitespace, in any case.
    fn from_str(phrase: &str) -> Result<Self, PhraseError> {
        // ASCII lowercase keeps the length <= phrase.len() so `words` never reallocates unzeroed.
        let words = phrase.split_whitespace().enumerate().fold(
            Zeroizing::new(String::with_capacity(phrase.len())),
            |mut words, (index, word)| {
                if index > 0 {
                    words.push(' ');
                }
                words.extend(word.chars().map(|ch| ch.to_ascii_lowercase()));
                words
            },
        );
        bip39::Mnemonic::parse_in_normalized(Language::English, &words)
            .map(Self::new)
            .map_err(|error| match error {
                bip39::Error::AmbiguousLanguages(_) | bip39::Error::BadEntropyBitCount(_) => {
                    PhraseError::Bip39(error)
                }
                bip39::Error::BadWordCount(count) => PhraseError::WordCount { count },
                bip39::Error::InvalidChecksum => PhraseError::Checksum,
                bip39::Error::UnknownWord(index) => PhraseError::UnknownWord {
                    position: index + 1,
                },
            })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ReadMnemonicError {
    #[error("no mnemonic at {path}: no wallet has been created or restored in the data dir")]
    Missing { path: String },
    #[error("{path} is not a valid mnemonic")]
    Phrase {
        path: String,
        #[source]
        source: PhraseError,
    },
    #[error("the data dir holds LDK Node's raw seed {path}, which has no mnemonic")]
    RawSeed { path: String },
    #[error("reading {path}")]
    Read {
        path: String,
        #[source]
        source: io::Error,
    },
    #[error("{path} has mode {mode:04o}, with group or other bits set; it must be 0400")]
    Unprotected { path: String, mode: u32 },
}

/// Whether a mnemonic file's `mode` keeps every other user out: no group or other bit set.
#[expect(clippy::verbose_bit_mask, reason = "the mask states the rule")]
fn protected(mode: u32) -> bool {
    mode & 0o077 == 0
}

#[derive(Debug, thiserror::Error)]
pub enum WriteMnemonicError {
    #[error("the data dir already holds a wallet: {path}")]
    Exists { path: String },
    /// A word count BIP39 refuses, which 12 is not.
    #[error("generating a mnemonic")]
    Generate(#[source] bip39::Error),
    #[error("listing the data dir {data_dir}")]
    List {
        data_dir: NetworkDir,
        #[source]
        source: io::Error,
    },
    #[error(transparent)]
    Lock(LockError),
    #[error("the data dir {data_dir} holds {entry}; a wallet is made only in an empty one")]
    NotEmpty { data_dir: NetworkDir, entry: String },
    #[error("removing {path}, left by an earlier write")]
    RemoveTemp {
        path: String,
        #[source]
        source: io::Error,
    },
    #[error("renaming {path} to {FILE}")]
    Rename {
        path: String,
        #[source]
        source: io::Error,
    },
    #[error("making the data dir {data_dir} the user's alone")]
    SetMode {
        data_dir: NetworkDir,
        #[source]
        source: io::Error,
    },
    #[error("syncing the data dir {data_dir}; its mnemonic is written but may not survive a crash")]
    SyncDataDir {
        data_dir: NetworkDir,
        #[source]
        source: io::Error,
    },
    #[error("writing {path}")]
    Write {
        path: String,
        #[source]
        source: io::Error,
    },
}

/// Whether a data dir holding `entry` is empty enough to make a wallet in.
fn spare(entry: &str) -> bool {
    entry == LOCK_FILE || entry == TEMP
}

impl Mnemonic {
    /// Builds a mnemonic from raw BIP39 entropy (16, 20, 24, 28 or 32 bytes), without going
    /// through a phrase string.
    ///
    /// # Errors
    ///
    /// `entropy` is not 128, 160, 192, 224 or 256 bits.
    pub fn from_entropy(entropy: &[u8]) -> Result<Self, EntropyError> {
        bip39::Mnemonic::from_entropy_in(Language::English, entropy)
            .map(Self::new)
            .map_err(|error| match error {
                bip39::Error::AmbiguousLanguages(_)
                | bip39::Error::BadWordCount(_)
                | bip39::Error::InvalidChecksum
                | bip39::Error::UnknownWord(_) => EntropyError::Bip39(error),
                bip39::Error::BadEntropyBitCount(bits) => EntropyError::BitCount { bits },
            })
    }

    /// Generates a 12-word mnemonic from the operating system's randomness and writes it into
    /// `data_dir` with [`Mnemonic::write`]; blocking.
    ///
    /// # Errors
    ///
    /// As [`Mnemonic::write`].
    pub fn create(data_dir: &NetworkDir) -> Result<Self, WriteMnemonicError> {
        let mnemonic = bip39::Mnemonic::generate_in(Language::English, WordCount::Words12)
            .map(Self::new)
            .map_err(WriteMnemonicError::Generate)?;
        mnemonic.write(data_dir)?;
        Ok(mnemonic)
    }

    /// Reads the mnemonic in `data_dir`, without its lock; blocking. A file other users may
    /// read or write is refused before its phrase is read.
    ///
    /// # Errors
    ///
    /// The data dir holds LDK Node's raw seed or no mnemonic, or the file is open to other
    /// users, cannot be read or is not a valid phrase.
    pub fn read(data_dir: &NetworkDir) -> Result<Self, ReadMnemonicError> {
        let seed = data_dir.file(RAW_SEED);
        match fs::symlink_metadata(&seed) {
            Ok(_) => {
                return Err(ReadMnemonicError::RawSeed {
                    path: seed.display().to_string(),
                });
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(ReadMnemonicError::Read {
                    path: seed.display().to_string(),
                    source,
                });
            }
        }
        let path = data_dir.file(FILE).display().to_string();
        let read = |source| ReadMnemonicError::Read {
            path: path.clone(),
            source,
        };
        let mut file = File::open(&path).map_err(|source| match source.kind() {
            io::ErrorKind::NotFound => ReadMnemonicError::Missing { path: path.clone() },
            _ => read(source),
        })?;
        // The mode of the file opened, so no swap between the check and the read gets past it.
        let mode = file.metadata().map_err(read)?.mode() & 0o7777;
        if !protected(mode) {
            return Err(ReadMnemonicError::Unprotected { path, mode });
        }
        let mut raw = Zeroizing::new(vec![0_u8; MAX_FILE]);
        let mut len = 0;
        while let Some(rest) = raw.get_mut(len..).filter(|rest| !rest.is_empty()) {
            match file.read(rest) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(read(error)),
                Ok(0) => break,
                Ok(n) => len += n,
            }
        }
        raw.truncate(len);
        let phrase = match String::from_utf8(mem::take(&mut *raw)) {
            Err(error) => {
                let utf8 = error.utf8_error();
                drop(Zeroizing::new(error.into_bytes()));
                return Err(read(io::Error::new(io::ErrorKind::InvalidData, utf8)));
            }
            Ok(phrase) => Zeroizing::new(phrase),
        };
        phrase
            .parse()
            .map_err(|source| ReadMnemonicError::Phrase { path, source })
    }

    /// The words, in order.
    pub fn words(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.phrase.words()
    }

    fn seed_with(&self, derive: impl FnOnce(&bip39::Mnemonic) -> [u8; 64]) -> &[u8; 64] {
        self.seed.get_or_init(|| {
            let derived = Zeroizing::new(derive(&self.phrase));
            let mut boxed = Box::new(Zeroizing::new([0; 64]));
            boxed.copy_from_slice(&*derived);
            boxed
        })
    }

    /// The mnemonic's BIP39 seed, with no passphrase.
    fn seed(&self) -> &[u8; 64] {
        self.seed_with(|phrase| phrase.to_seed_normalized(""))
    }

    /// The node's entropy: the mnemonic's BIP39 seed, with no passphrase, derived lazily once and
    /// kept zeroized alongside the phrase. Its `Debug` and `Display` show none of it (spec 01,
    /// External evidence; spec 02, External evidence).
    pub fn entropy(&self) -> NodeEntropy {
        // LDK Node `f6de704` (`src/entropy.rs:48-60`): `NodeEntropy` is `Copy` without `Zeroize`,
        // so cache the zeroized seed bytes and construct `NodeEntropy` via `from_seed_bytes`.
        NodeEntropy::from_seed_bytes(*self.seed())
    }

    /// The VSS `store_id` of this mnemonic's wallet on `network` (spec 05, Store identity):
    /// HMAC-SHA256, keyed by the private key at BIP32 `m/877'` of the seed [`Mnemonic::entropy`]
    /// gives LDK Node, over `"tender-vss-store-id-v1:"` and the network's name.
    ///
    /// # Errors
    ///
    /// The seed gives no BIP32 master key. [`VssStoreIdError::Derivation`] carries only bitcoin's
    /// depth overflow, which `m/877'` of a master never hits.
    ///
    /// # Panics
    ///
    /// bitcoin 0.32.102 panics where `IL` (even zero, which BIP 32 accepts) or the child is no
    /// secret key (`src/bip32.rs:643-646`), odds below 2^-127; LDK Node's builder panics too.
    pub fn vss_store_id(&self, network: Network) -> Result<VssStoreId, VssStoreIdError> {
        let secp = Secp256k1::signing_only();
        // BIP 32, "Master key generation": no network enters the key; `NetworkKind` sets only
        // the serialized version, so LDK Node's `Xpriv::new_master(network, ..)` gives these bytes.
        let mut master = Xpriv::new_master(NetworkKind::Test, self.seed())
            .map_err(VssStoreIdError::MasterKey)?;
        let derived = master.derive_priv(&secp, &[VSS_CHILD]);
        // Erases both `private_key`s and `key` only, not chain codes or HMAC pads. bitcoin copies
        // the master (`bip32.rs:613`); secp256k1 0.29.100 warns of other copies (`macros.rs:67-75`).
        master.private_key.non_secure_erase();
        let mut vss = derived.map_err(VssStoreIdError::Derivation)?;
        let key = Zeroizing::new(vss.private_key.secret_bytes());
        vss.private_key.non_secure_erase();
        let mut engine = HmacEngine::<sha256::Hash>::new(&*key);
        engine.input(STORE_ID_TAG);
        engine.input(network.dir().as_bytes());
        let id = Hmac::<sha256::Hash>::from_engine(engine);
        Ok(VssStoreId(id.to_byte_array().to_lower_hex_string()))
    }

    /// Writes the mnemonic into `data_dir`, holding its lock, if the data dir is missing or
    /// holds only the lock file and a temporary file an earlier write left; blocking. A restore
    /// is this write of a parsed phrase.
    ///
    /// # Errors
    ///
    /// The data dir cannot be locked or listed, already holds a mnemonic or anything else, or
    /// the file cannot be written, renamed or synced.
    pub fn write(&self, data_dir: &NetworkDir) -> Result<(), WriteMnemonicError> {
        let lock::Locked {
            dir: ref data_dir,
            file: _lock,
        } = lock::locked(data_dir).map_err(WriteMnemonicError::Lock)?;
        let list = |source| WriteMnemonicError::List {
            data_dir: data_dir.clone(),
            source,
        };
        let existing = data_dir.file(FILE);
        match fs::symlink_metadata(&existing) {
            Ok(_) => {
                return Err(WriteMnemonicError::Exists {
                    path: existing.display().to_string(),
                });
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(source) => return Err(list(source)),
        }
        if let Some(entry) = fs::read_dir(data_dir.as_ref())
            .map_err(list)?
            .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
            .find(|entry| entry.as_ref().map_or(true, |entry| !spare(entry)))
            .transpose()
            .map_err(list)?
        {
            return Err(WriteMnemonicError::NotEmpty {
                data_dir: data_dir.clone(),
                entry,
            });
        }
        fs::set_permissions(data_dir.as_ref(), Permissions::from_mode(0o700)).map_err(
            |source| WriteMnemonicError::SetMode {
                data_dir: data_dir.clone(),
                source,
            },
        )?;
        let temp = data_dir.file(TEMP);
        let path = temp.display().to_string();
        match fs::remove_file(&temp) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                return Err(WriteMnemonicError::RemoveTemp {
                    path,
                    source: error,
                });
            }
            _ => {}
        }
        let write = |source| WriteMnemonicError::Write {
            path: path.clone(),
            source,
        };
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o400)
            .open(&temp)
            .map_err(write)?;
        writeln!(file, "{}", self.phrase).map_err(write)?;
        file.sync_all().map_err(write)?;
        fs::rename(&temp, data_dir.file(FILE)).map_err(|source| WriteMnemonicError::Rename {
            path: path.clone(),
            source,
        })?;
        File::open(data_dir.as_ref())
            .and_then(|dir| dir.sync_all())
            .map_err(|source| WriteMnemonicError::SyncDataDir {
                data_dir: data_dir.clone(),
                source,
            })
    }
}

#[cfg(test)]
mod tests {
    use tender_ldk_engine::bitcoin::secp256k1::SecretKey;

    use super::*;
    use crate::temp_data_dir::TempDataDir;

    /// BIP39's first English test vector, entropy 0x00 x 16.
    const VECTOR: &str = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

    fn vector() -> Mnemonic {
        VECTOR.parse().unwrap()
    }

    /// [`VECTOR`]'s store ids, computed apart from this code with Python's standard library:
    /// PBKDF2-HMAC-SHA512 for the BIP39 seed, HMAC-SHA512 and modular addition for BIP32's master
    /// key and `m/877'` (checked against BIP 32 test vector 1's `m/0H`), then spec 05's HMAC.
    fn expected_store_id(network: Network) -> &'static str {
        match network {
            Network::Regtest => "83b333550d9f63df8caef777aa8d6aa9de2fd9254e3607c28d73181bf23be360",
            Network::Signet => "547a72af3659bd1d06738373425c6c063f65415efb183be8e8fa2c4502388206",
        }
    }

    #[test]
    fn the_vss_store_id_is_spec_05s_derivation_as_an_independent_vector_has_it() {
        for network in Network::ALL {
            let id = vector().vss_store_id(network).unwrap();
            assert_eq!(id.as_str(), expected_store_id(network), "{network}");
            assert_eq!(id.to_string(), expected_store_id(network), "{network}");
        }
    }

    #[test]
    fn a_vss_store_id_is_64_lowercase_hex_and_differs_by_network() {
        let ids: Vec<VssStoreId> = Network::ALL
            .into_iter()
            .map(|network| vector().vss_store_id(network).unwrap())
            .collect();
        for id in &ids {
            assert_eq!(id.as_str().len(), 64, "{id}");
            assert!(
                id.as_str()
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
                "{id}"
            );
        }
        let distinct: std::collections::BTreeSet<&str> =
            ids.iter().map(VssStoreId::as_str).collect();
        assert_eq!(distinct.len(), ids.len());
    }

    #[test]
    fn a_vss_store_id_error_names_no_key_material() {
        // What `new_master`'s `?` makes of a seed whose master key is zero or over the order.
        let master =
            bip32::Error::from(SecretKey::from_slice(&[0; 32]).expect_err("zero is no secret key"));
        let mut deep = Xpriv::new_master(NetworkKind::Test, &[7; 64]).unwrap();
        deep.depth = u8::MAX;
        let derivation = deep
            .derive_priv(&Secp256k1::signing_only(), &[VSS_CHILD])
            .expect_err("no child below depth 255");
        for (error, step, debug) in [
            (
                VssStoreIdError::Derivation(derivation),
                "deriving m/877' from the master key failed",
                "Derivation(MaximumDepthExceeded)",
            ),
            (
                VssStoreIdError::MasterKey(master),
                "the seed gives no BIP32 master key",
                "MasterKey(Secp256k1(InvalidSecretKey))",
            ),
        ] {
            assert_eq!(
                error.to_string(),
                format!("deriving the VSS store_id: {step}")
            );
            assert_eq!(format!("{error:?}"), debug);
        }
    }

    #[test]
    fn a_phrase_parses_whatever_its_whitespace_and_case() {
        let phrase = format!("  {}\n", VECTOR.to_uppercase().replace(' ', " \t "));
        let parsed: Mnemonic = phrase.parse().unwrap();
        assert_eq!(parsed.words().collect::<Vec<_>>().join(" "), VECTOR);
    }

    #[test]
    fn a_24_word_phrase_parses() {
        let phrase = [["abandon"; 23].as_slice(), &["art"]].concat().join(" ");
        assert_eq!(phrase.parse::<Mnemonic>().unwrap().words().count(), 24);
    }

    #[test]
    fn an_unknown_word_is_named_by_its_position_never_itself() {
        let phrase = VECTOR.replacen("abandon abandon abandon", "abandon abandon zzyzx", 1);
        let error = phrase.parse::<Mnemonic>().unwrap_err();
        assert_eq!(error, PhraseError::UnknownWord { position: 3 });
        assert!(!format!("{error} {error:?}").contains("zzyzx"));
    }

    #[test]
    fn a_phrase_whose_checksum_does_not_match_is_refused() {
        let phrase = VECTOR.replace("about", "abandon");
        assert_eq!(
            phrase.parse::<Mnemonic>().unwrap_err(),
            PhraseError::Checksum
        );
    }

    #[test]
    fn a_word_count_bip39_does_not_have_is_refused() {
        let phrase = VECTOR.replacen("abandon ", "", 1);
        assert_eq!(
            phrase.parse::<Mnemonic>().unwrap_err(),
            PhraseError::WordCount { count: 11 }
        );
    }

    #[test]
    fn the_mnemonics_debug_shows_no_word() {
        let mnemonic = vector();
        let _ = mnemonic.entropy();
        let shown = format!("{mnemonic:?} {mnemonic:#?}");
        assert_eq!(shown, "Mnemonic(..) Mnemonic(..)");
    }

    #[test]
    fn entropy_derives_the_bip39_seed_lazily_once_and_matches_ldk_node() {
        use std::cell::Cell;

        let mnemonic = vector();
        assert!(mnemonic.seed.get().is_none());

        let derivations = Cell::new(0_usize);
        let derive = |phrase: &bip39::Mnemonic| {
            derivations.set(derivations.get() + 1);
            phrase.to_seed_normalized("")
        };
        let first = *mnemonic.seed_with(derive);
        let second = *mnemonic.seed_with(derive);
        assert_eq!(derivations.get(), 1);
        assert_eq!(first, second);

        let expected = bip39::Mnemonic::parse_in_normalized(Language::English, VECTOR)
            .unwrap()
            .to_seed("");
        assert_eq!(first, expected);

        let fresh = vector();
        assert!(fresh.seed.get().is_none());
        let via_entropy = fresh.entropy();
        assert_eq!(fresh.seed.get().map(|seed| ***seed), Some(expected));
        let cached_addr = std::ptr::from_ref::<[u8; 64]>(&**fresh.seed.get().unwrap());
        let moved = fresh;
        assert_eq!(
            std::ptr::from_ref::<[u8; 64]>(&**moved.seed.get().unwrap()),
            cached_addr
        );
        let via_ldk = NodeEntropy::from_bip39_mnemonic(
            bip39::Mnemonic::parse_in_normalized(Language::English, VECTOR).unwrap(),
            None,
        );
        let node_id = |entropy: NodeEntropy| {
            use std::sync::Arc;

            use tender_ldk_engine::lightning::util::persist::PaginatedKVStoreSyncWrapper;

            let mut builder =
                tender_ldk_engine::Builder::from_config(tender_ldk_engine::config::Config {
                    storage_dir_path: String::new(),
                    network: tender_ldk_engine::bitcoin::Network::Regtest,
                    ..tender_ldk_engine::config::Config::default()
                });
            builder.set_log_facade_logger();
            builder.set_chain_source_esplora("http://127.0.0.1:1".to_string(), None);
            builder
                .build_with_store(
                    entropy,
                    PaginatedKVStoreSyncWrapper(Arc::new(crate::kv::Memory::default())),
                )
                .unwrap()
                .node_id()
        };
        assert_eq!(node_id(via_entropy), node_id(via_ldk));
        assert_eq!(node_id(moved.entropy()), node_id(via_ldk));
    }

    #[test]
    fn raw_entropy_round_trips_through_its_bip39_phrase() {
        let twelve = Mnemonic::from_entropy(&[0; 16]).unwrap();
        assert_eq!(twelve.words().collect::<Vec<_>>().join(" "), VECTOR);
        let twenty_four = Mnemonic::from_entropy(&[0; 32]).unwrap();
        let expected_24 = [["abandon"; 23].as_slice(), &["art"]].concat().join(" ");
        assert_eq!(
            twenty_four.words().collect::<Vec<_>>().join(" "),
            expected_24
        );
        let shown = format!("{twelve:?} {twelve:#?}");
        assert!(!shown.contains("abandon"), "{shown}");
        assert!(!shown.contains("about"), "{shown}");
    }

    #[test]
    fn invalid_entropy_lengths_are_refused_without_leaking_bytes() {
        for bytes in [0_usize, 15, 17, 36] {
            let secret = vec![0xab; bytes];
            let error = Mnemonic::from_entropy(&secret).unwrap_err();
            assert_eq!(error, EntropyError::BitCount { bits: bytes * 8 });
            let shown = format!("{error} {error:?}");
            assert!(!shown.contains("ab"), "{shown}");
            assert!(!shown.contains("171"), "{shown}");
        }
    }

    #[test]
    fn a_created_mnemonic_has_12_words_and_is_what_a_read_returns() {
        let dir = TempDataDir::new("mnemonic-created");
        let created = Mnemonic::create(&dir.0).unwrap();
        assert_eq!(created.words().count(), 12);
        let read = Mnemonic::read(&dir.0).unwrap();
        assert!(created.words().eq(read.words()));
    }

    #[test]
    fn the_mnemonic_file_is_the_users_alone_and_ends_its_line() {
        let dir = TempDataDir::new("mnemonic-mode");
        let created = Mnemonic::create(&dir.0).unwrap();
        let file = dir.0.file(FILE);
        assert_eq!(fs::metadata(&file).unwrap().mode() & 0o777, 0o400);
        assert_eq!(fs::metadata(dir.0.as_ref()).unwrap().mode() & 0o777, 0o700);
        let phrase = created.words().collect::<Vec<_>>().join(" ");
        assert_eq!(fs::read_to_string(file).unwrap(), format!("{phrase}\n"));
    }

    #[test]
    fn a_create_makes_a_missing_data_dir_and_its_network_dir_the_users_alone() {
        let dir = TempDataDir::new("mnemonic-dirs-made");
        Mnemonic::create(&dir.0).unwrap();
        let data_dir = dir.data_dir();
        for path in [dir.0.as_ref(), std::path::Path::new(data_dir.as_ref())] {
            assert_eq!(
                fs::metadata(path).unwrap().mode() & 0o777,
                0o700,
                "{path:?}"
            );
        }
    }

    #[test]
    fn a_create_leaves_the_mode_of_a_data_dir_that_exists() {
        let dir = TempDataDir::new("mnemonic-data-dir-kept");
        let data_dir = dir.data_dir();
        fs::create_dir(data_dir.as_ref()).unwrap();
        fs::set_permissions(data_dir.as_ref(), Permissions::from_mode(0o755)).unwrap();
        Mnemonic::create(&dir.0).unwrap();
        assert_eq!(
            fs::metadata(data_dir.as_ref()).unwrap().mode() & 0o777,
            0o755
        );
    }

    #[test]
    fn a_create_makes_an_existing_data_dir_the_users_alone() {
        let dir = TempDataDir::new("mnemonic-dir-mode");
        fs::create_dir_all(&dir.0).unwrap();
        fs::set_permissions(dir.0.as_ref(), Permissions::from_mode(0o755)).unwrap();
        Mnemonic::create(&dir.0).unwrap();
        assert_eq!(fs::metadata(dir.0.as_ref()).unwrap().mode() & 0o777, 0o700);
    }

    #[test]
    fn a_create_writes_over_a_temporary_file_an_earlier_one_left() {
        let dir = TempDataDir::new("mnemonic-stale-temp");
        fs::create_dir_all(&dir.0).unwrap();
        let temp = dir.0.file(TEMP);
        fs::write(&temp, "left\n").unwrap();
        fs::set_permissions(&temp, Permissions::from_mode(0o400)).unwrap();
        Mnemonic::create(&dir.0).unwrap();
        assert!(!temp.exists());
        assert!(Mnemonic::read(&dir.0).is_ok());
    }

    #[test]
    fn a_create_refuses_a_data_dir_holding_anything_else() {
        let dir = TempDataDir::new("mnemonic-not-empty");
        fs::create_dir_all(&dir.0).unwrap();
        fs::write(dir.0.file("wallet.sqlite"), []).unwrap();
        assert!(matches!(
            Mnemonic::create(&dir.0),
            Err(WriteMnemonicError::NotEmpty { entry, .. }) if entry == "wallet.sqlite"
        ));
        assert!(!dir.0.file(FILE).exists());
    }

    #[test]
    fn a_create_never_replaces_a_mnemonic_whatever_else_the_data_dir_holds() {
        let dir = TempDataDir::new("mnemonic-replace");
        let first = Mnemonic::create(&dir.0).unwrap();
        for file in ["a", "ldk_node.log", "wallet.sqlite", "z"] {
            fs::write(dir.0.file(file), []).unwrap();
        }
        assert!(matches!(
            Mnemonic::create(&dir.0),
            Err(WriteMnemonicError::Exists { .. })
        ));
        assert!(first.words().eq(Mnemonic::read(&dir.0).unwrap().words()));
    }

    #[test]
    fn a_restore_writes_the_phrase_it_is_given_at_its_length() {
        let dir = TempDataDir::new("mnemonic-restore");
        let phrase = [["abandon"; 23].as_slice(), &["art"]].concat().join(" ");
        phrase.parse::<Mnemonic>().unwrap().write(&dir.0).unwrap();
        let read = Mnemonic::read(&dir.0).unwrap();
        assert_eq!(read.words().collect::<Vec<_>>().join(" "), phrase);
    }

    #[test]
    fn a_restore_never_replaces_a_mnemonic() {
        let dir = TempDataDir::new("mnemonic-restore-replace");
        let first = Mnemonic::create(&dir.0).unwrap();
        assert!(matches!(
            vector().write(&dir.0),
            Err(WriteMnemonicError::Exists { .. })
        ));
        assert!(first.words().eq(Mnemonic::read(&dir.0).unwrap().words()));
    }

    #[test]
    fn a_create_on_a_locked_data_dir_is_refused() {
        let dir = TempDataDir::new("mnemonic-locked");
        let _held = lock::locked(&dir.0).unwrap();
        assert!(matches!(
            Mnemonic::create(&dir.0),
            Err(WriteMnemonicError::Lock(LockError::InUse { .. }))
        ));
    }

    #[test]
    fn a_read_refuses_a_raw_seed() {
        let dir = TempDataDir::new("mnemonic-raw-seed");
        fs::create_dir_all(&dir.0).unwrap();
        fs::write(dir.0.file(RAW_SEED), [7; 64]).unwrap();
        assert!(matches!(
            Mnemonic::read(&dir.0),
            Err(ReadMnemonicError::RawSeed { .. })
        ));
    }

    #[test]
    fn a_read_of_a_data_dir_with_no_mnemonic_says_it_is_missing() {
        let dir = TempDataDir::new("mnemonic-missing");
        fs::create_dir_all(&dir.0).unwrap();
        assert!(matches!(
            Mnemonic::read(&dir.0),
            Err(ReadMnemonicError::Missing { .. })
        ));
    }

    #[test]
    fn a_read_of_an_invalid_file_names_what_is_wrong_never_a_word() {
        let dir = TempDataDir::new("mnemonic-invalid");
        fs::create_dir_all(&dir.0).unwrap();
        fs::write(dir.0.file(FILE), VECTOR.replace("about", "zzyzx")).unwrap();
        fs::set_permissions(dir.0.file(FILE), Permissions::from_mode(0o400)).unwrap();
        let error = Mnemonic::read(&dir.0).unwrap_err();
        let shown = format!("{} {error:?}", tender_core::report::causes(&error));
        assert!(matches!(
            error,
            ReadMnemonicError::Phrase {
                source: PhraseError::UnknownWord { position: 12 },
                ..
            }
        ));
        assert!(!shown.contains("zzyzx"), "{shown}");
        assert!(!shown.contains("abandon"), "{shown}");
    }

    #[test]
    fn a_read_that_fails_keeps_its_cause() {
        let dir = TempDataDir::new("mnemonic-unreadable");
        // The owner's alone, so the read, not the mode check, is what fails.
        std::os::unix::fs::DirBuilderExt::mode(fs::DirBuilder::new().recursive(true), 0o700)
            .create(dir.0.file(FILE))
            .unwrap();
        assert!(matches!(
            Mnemonic::read(&dir.0),
            Err(ReadMnemonicError::Read { source, .. }) if source.kind() == io::ErrorKind::IsADirectory
        ));
    }

    /// A read of a wallet whose mnemonic file has `mode`, and the phrase's word pairs.
    fn read_with_mode(test: &str, mode: u32) -> (Result<Mnemonic, ReadMnemonicError>, Vec<String>) {
        let dir = TempDataDir::new(test);
        let created = Mnemonic::create(&dir.0).unwrap();
        let words: Vec<&str> = created.words().collect();
        let pairs = words.windows(2).map(|pair| pair.join(" ")).collect();
        fs::set_permissions(dir.0.file(FILE), Permissions::from_mode(mode)).unwrap();
        (Mnemonic::read(&dir.0), pairs)
    }

    /// Asserts `read` refused a mnemonic of `mode`, naming the file and the mode and no part of
    /// the phrase.
    fn assert_refused_as_unprotected(
        (read, pairs): (Result<Mnemonic, ReadMnemonicError>, Vec<String>),
        mode: u32,
    ) {
        let error = read.unwrap_err();
        let shown = tender_core::report::causes(&error);
        let ReadMnemonicError::Unprotected { path, mode: found } = &error else {
            panic!("not refused as unprotected: {shown}");
        };
        assert_eq!(*found, mode);
        assert!(shown.contains(path.as_str()), "{shown}");
        assert!(path.ends_with(FILE), "{path}");
        let rest = shown.replace(path.as_str(), "");
        assert!(rest.contains(&format!("{mode:04o}")), "{rest}");
        assert!(pairs.iter().all(|pair| !shown.contains(pair.as_str())));
    }

    #[test]
    fn a_read_takes_a_mnemonic_with_mode_0400() {
        assert!(read_with_mode("mode-owner-read", 0o400).0.is_ok());
    }

    #[test]
    fn a_read_refuses_a_mnemonic_with_mode_0440() {
        assert_refused_as_unprotected(read_with_mode("mode-group-read", 0o440), 0o440);
    }

    #[test]
    fn a_read_refuses_a_mnemonic_with_mode_0404() {
        assert_refused_as_unprotected(read_with_mode("mode-other-read", 0o404), 0o404);
    }

    #[test]
    fn a_read_refuses_a_mnemonic_with_mode_0620() {
        assert_refused_as_unprotected(read_with_mode("mode-group-write", 0o620), 0o620);
    }

    #[test]
    fn a_mode_with_no_group_or_other_bit_is_protected() {
        assert!([0o400, 0o600, 0o700].into_iter().all(protected));
    }

    #[test]
    fn a_mode_with_any_group_or_other_bit_is_not_protected() {
        assert!(
            (0..6)
                .map(|bit| 0o400 | (1 << bit))
                .all(|mode| !protected(mode))
        );
    }
}
