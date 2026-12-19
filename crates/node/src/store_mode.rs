//! Spec 04, Choosing a store: local data-dir binding in `store.mode`.

#[cfg(feature = "storage-sqlite")]
use std::collections::BTreeMap;
use std::fmt;
#[cfg(feature = "storage-sqlite")]
use std::fs::{self, File, OpenOptions};
use std::io;
#[cfg(feature = "storage-sqlite")]
use std::io::{Read, Write};
use std::num::ParseIntError;
#[cfg(feature = "storage-sqlite")]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(feature = "storage-sqlite")]
use std::str::FromStr;

use crate::NetworkDir;

/// The store-binding file in the network's data dir (mode `0600`).
pub(crate) const FILE: &str = "store.mode";
#[cfg(feature = "storage-sqlite")]
const TEMP: &str = "store.mode.tmp";
/// The only `store.mode` format version this build writes and accepts.
#[cfg(feature = "storage-sqlite")]
pub(crate) const VERSION: u32 = 1;
#[cfg(feature = "storage-sqlite")]
const MAX_FILE: usize = 4096;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StoreModeState {
    Initializing,
    Ready,
}

impl fmt::Display for StoreModeState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Initializing => "initializing",
            Self::Ready => "ready",
        })
    }
}

#[cfg(feature = "storage-sqlite")]
impl FromStr for StoreModeState {
    type Err = StoreModeParseError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "initializing" => Ok(Self::Initializing),
            "ready" => Ok(Self::Ready),
            other => Err(StoreModeParseError::InvalidState {
                value: other.to_string(),
            }),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StoreBackend {
    Sqlite,
    Vss { store_id: String, url: String },
}

impl fmt::Display for StoreBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sqlite => f.write_str("sqlite"),
            Self::Vss { store_id, url } => write!(f, "vss ({url}, store_id {store_id})"),
        }
    }
}

#[cfg(feature = "storage-sqlite")]
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StoreMode {
    pub(crate) backend: StoreBackend,
    pub(crate) state: StoreModeState,
}

#[cfg(feature = "storage-sqlite")]
impl fmt::Display for StoreMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "version={VERSION}")?;
        match &self.backend {
            StoreBackend::Sqlite => writeln!(f, "backend=sqlite")?,
            StoreBackend::Vss { store_id, url } => {
                writeln!(f, "backend=vss")?;
                writeln!(f, "vss_url={url}")?;
                writeln!(f, "store_id={store_id}")?;
            }
        }
        writeln!(f, "state={}", self.state)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum StoreModeParseError {
    #[error("duplicate key {key:?}")]
    DuplicateKey { key: String },
    #[error("empty value for key {key:?}")]
    EmptyValue { key: String },
    #[error("invalid state {value:?}; expected \"initializing\" or \"ready\"")]
    InvalidState { value: String },
    #[error("missing required field {field:?}")]
    MissingField { field: &'static str },
    #[error("line {line} is not a key=value entry")]
    NotKeyValue { line: usize },
    #[error("not valid UTF-8")]
    NotUtf8,
    #[error("unexpected field {key:?} for backend {backend:?}")]
    UnexpectedField { key: String, backend: &'static str },
    #[error("unknown backend {value:?}")]
    UnknownBackend { value: String },
    #[error("unknown key {key:?}")]
    UnknownKey { key: String },
    #[error("store.mode version {found} is not supported (expected {known})")]
    UnsupportedVersion { found: u32, known: u32 },
    #[error("invalid version {value:?}")]
    VersionParse {
        value: String,
        #[source]
        source: ParseIntError,
    },
}

#[cfg(feature = "storage-sqlite")]
impl FromStr for StoreMode {
    type Err = StoreModeParseError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let mut fields = BTreeMap::new();
        for (index, raw_line) in text.lines().enumerate() {
            let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
            if line.is_empty() {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                return Err(StoreModeParseError::NotKeyValue { line: index + 1 });
            };
            if !matches!(
                key,
                "version" | "backend" | "state" | "vss_url" | "store_id"
            ) {
                return Err(StoreModeParseError::UnknownKey {
                    key: key.to_string(),
                });
            }
            if value.is_empty() {
                return Err(StoreModeParseError::EmptyValue {
                    key: key.to_string(),
                });
            }
            if fields.insert(key, value).is_some() {
                return Err(StoreModeParseError::DuplicateKey {
                    key: key.to_string(),
                });
            }
        }

        let version_raw = fields
            .remove("version")
            .ok_or(StoreModeParseError::MissingField { field: "version" })?;
        let found: u32 =
            version_raw
                .parse()
                .map_err(|source| StoreModeParseError::VersionParse {
                    value: version_raw.to_string(),
                    source,
                })?;
        if found != VERSION {
            return Err(StoreModeParseError::UnsupportedVersion {
                found,
                known: VERSION,
            });
        }

        let state = fields
            .remove("state")
            .ok_or(StoreModeParseError::MissingField { field: "state" })?
            .parse::<StoreModeState>()?;

        let backend_raw = fields
            .remove("backend")
            .ok_or(StoreModeParseError::MissingField { field: "backend" })?;
        let backend = match backend_raw {
            "sqlite" => {
                if let Some((key, _)) = fields.into_iter().next() {
                    return Err(StoreModeParseError::UnexpectedField {
                        key: key.to_string(),
                        backend: "sqlite",
                    });
                }
                StoreBackend::Sqlite
            }
            "vss" => {
                let url = fields
                    .remove("vss_url")
                    .ok_or(StoreModeParseError::MissingField { field: "vss_url" })?
                    .to_string();
                let store_id = fields
                    .remove("store_id")
                    .ok_or(StoreModeParseError::MissingField { field: "store_id" })?
                    .to_string();
                StoreBackend::Vss { store_id, url }
            }
            other => {
                return Err(StoreModeParseError::UnknownBackend {
                    value: other.to_string(),
                });
            }
        };

        Ok(Self { backend, state })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum StoreModeError {
    #[error("{path} binds this data dir to {recorded}, not {configured}")]
    BackendMismatch {
        path: String,
        configured: StoreBackend,
        recorded: StoreBackend,
    },
    #[error("{path} is corrupt")]
    Corrupt {
        path: String,
        #[source]
        source: StoreModeParseError,
    },
    #[error("reading {path}")]
    Read {
        path: String,
        #[source]
        source: io::Error,
    },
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
    #[error(
        "{path} marks the sqlite store ready, but {store_path} is missing; refusing to create an empty store"
    )]
    StoreMissing { path: String, store_path: String },
    #[error("syncing the data dir {data_dir} after updating {FILE}")]
    SyncDir {
        data_dir: NetworkDir,
        #[source]
        source: io::Error,
    },
    #[error("{path} exceeds {max_bytes} bytes")]
    TooLarge { path: String, max_bytes: usize },
    #[error("writing {path}")]
    Write {
        path: String,
        #[source]
        source: io::Error,
    },
}

/// Reads `store.mode` in `data_dir`, returning `Ok(None)` when absent.
#[cfg(feature = "storage-sqlite")]
pub(crate) fn read(data_dir: &NetworkDir) -> Result<Option<StoreMode>, StoreModeError> {
    let path = data_dir.file(FILE);
    let shown = path.display().to_string();
    let file = match File::open(&path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(StoreModeError::Read {
                path: shown,
                source,
            });
        }
        Ok(file) => file,
    };
    let mut raw = Vec::new();
    file.take((MAX_FILE + 1) as u64)
        .read_to_end(&mut raw)
        .map_err(|source| StoreModeError::Read {
            path: shown.clone(),
            source,
        })?;
    if raw.len() > MAX_FILE {
        return Err(StoreModeError::TooLarge {
            path: shown,
            max_bytes: MAX_FILE,
        });
    }
    let text = String::from_utf8(raw).map_err(|_| StoreModeError::Corrupt {
        path: shown.clone(),
        source: StoreModeParseError::NotUtf8,
    })?;
    text.parse()
        .map(Some)
        .map_err(|source| StoreModeError::Corrupt {
            path: shown,
            source,
        })
}

/// Writes `mode` to `store.mode` atomically (mode `0600`, `sync_all`, rename, dir `sync_all`).
#[cfg(feature = "storage-sqlite")]
pub(crate) fn write(data_dir: &NetworkDir, mode: &StoreMode) -> Result<(), StoreModeError> {
    let temp = data_dir.file(TEMP);
    let temp_shown = temp.display().to_string();
    match fs::remove_file(&temp) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            return Err(StoreModeError::RemoveTemp {
                path: temp_shown,
                source: error,
            });
        }
        _ => {}
    }
    let failed_write = |source| StoreModeError::Write {
        path: temp_shown.clone(),
        source,
    };
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)
        .map_err(failed_write)?;
    write!(file, "{mode}").map_err(failed_write)?;
    file.sync_all().map_err(failed_write)?;
    fs::rename(&temp, data_dir.file(FILE)).map_err(|source| StoreModeError::Rename {
        path: temp_shown,
        source,
    })?;
    File::open(data_dir.as_ref())
        .and_then(|dir| dir.sync_all())
        .map_err(|source| StoreModeError::SyncDir {
            data_dir: data_dir.clone(),
            source,
        })
}

#[cfg(all(test, feature = "storage-sqlite"))]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::temp_data_dir::TempDataDir;

    #[test]
    fn sqlite_and_vss_store_modes_round_trip() {
        let cases = [
            StoreMode {
                backend: StoreBackend::Sqlite,
                state: StoreModeState::Initializing,
            },
            StoreMode {
                backend: StoreBackend::Sqlite,
                state: StoreModeState::Ready,
            },
            StoreMode {
                backend: StoreBackend::Vss {
                    url: "https://vss.example.com/vss".to_string(),
                    store_id: "store-abc-123".to_string(),
                },
                state: StoreModeState::Initializing,
            },
            StoreMode {
                backend: StoreBackend::Vss {
                    url: "https://vss.example.com/vss".to_string(),
                    store_id: "store-abc-123".to_string(),
                },
                state: StoreModeState::Ready,
            },
        ];
        for mode in cases {
            let formatted = mode.to_string();
            assert_eq!(formatted.parse::<StoreMode>(), Ok(mode), "{formatted}");
        }
    }

    #[test]
    fn malformed_or_unknown_store_mode_is_refused_with_a_specific_error() {
        assert_eq!(
            "version=2\nbackend=sqlite\nstate=ready\n".parse::<StoreMode>(),
            Err(StoreModeParseError::UnsupportedVersion { found: 2, known: 1 })
        );
        assert_eq!(
            "version=1\nbackend=filesystem\nstate=ready\n".parse::<StoreMode>(),
            Err(StoreModeParseError::UnknownBackend {
                value: "filesystem".to_string()
            })
        );
        assert_eq!(
            "version=1\nbackend=sqlite\nstate=broken\n".parse::<StoreMode>(),
            Err(StoreModeParseError::InvalidState {
                value: "broken".to_string()
            })
        );
        assert_eq!(
            "version=1\nbackend=sqlite\nstate=ready\nvss_url=https://x\n".parse::<StoreMode>(),
            Err(StoreModeParseError::UnexpectedField {
                key: "vss_url".to_string(),
                backend: "sqlite"
            })
        );
        assert_eq!(
            "version=1\nbackend=vss\nstate=ready\nvss_url=https://x\n".parse::<StoreMode>(),
            Err(StoreModeParseError::MissingField { field: "store_id" })
        );
        assert_eq!(
            "version=1\nbackend=sqlite\nbackend=sqlite\nstate=ready\n".parse::<StoreMode>(),
            Err(StoreModeParseError::DuplicateKey {
                key: "backend".to_string()
            })
        );
        assert_eq!(
            "version=1\nbadline\n".parse::<StoreMode>(),
            Err(StoreModeParseError::NotKeyValue { line: 2 })
        );
        assert_eq!(
            "version=1\nfoo=bar\n".parse::<StoreMode>(),
            Err(StoreModeParseError::UnknownKey {
                key: "foo".to_string()
            })
        );
        assert_eq!(
            "version=1\nbackend=\nstate=ready\n".parse::<StoreMode>(),
            Err(StoreModeParseError::EmptyValue {
                key: "backend".to_string()
            })
        );
    }

    #[test]
    fn write_creates_store_mode_0600_and_replaces_existing_file_atomically() {
        let dir = TempDataDir::new("store-mode-write");
        fs::create_dir_all(&dir.0).unwrap();
        let initial = StoreMode {
            backend: StoreBackend::Sqlite,
            state: StoreModeState::Initializing,
        };
        write(&dir.0, &initial).unwrap();
        assert_eq!(read(&dir.0).unwrap(), Some(initial));
        let mode = fs::metadata(dir.0.file(FILE)).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(!dir.0.file(TEMP).exists());

        let ready = StoreMode {
            backend: StoreBackend::Sqlite,
            state: StoreModeState::Ready,
        };
        write(&dir.0, &ready).unwrap();
        assert_eq!(read(&dir.0).unwrap(), Some(ready));
        let mode = fs::metadata(dir.0.file(FILE)).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn read_returns_none_when_store_mode_is_absent_and_refuses_non_utf8() {
        let dir = TempDataDir::new("store-mode-read");
        fs::create_dir_all(&dir.0).unwrap();
        assert_eq!(read(&dir.0).unwrap(), None);

        fs::write(dir.0.file(FILE), [0xff, 0xfe]).unwrap();
        assert!(matches!(
            read(&dir.0),
            Err(StoreModeError::Corrupt {
                source: StoreModeParseError::NotUtf8,
                ..
            })
        ));
    }
}
