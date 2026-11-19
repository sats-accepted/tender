//! Spec 01, The API: the Unix socket the daemon serves on, only its own user's.

use std::fmt;
use std::fs::{self, DirBuilder, Metadata};
use std::io::{self, ErrorKind};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use tokio::net::unix::SocketAddr;
use tokio::net::{UnixListener, UnixStream};

/// unix(7): `sun_path` is 108 bytes on Linux, its terminating NUL included.
const MAX_PATH_BYTES: usize = 107;

/// An absolute path that fits a Unix socket's address.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SocketPath(PathBuf);

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum SocketPathError {
    #[error("the socket path {path} names no file")]
    NoFileName { path: String },
    #[error("the socket path {path} is not absolute")]
    NotAbsolute { path: String },
    #[error(
        "the socket path {path} is {bytes} bytes; a Unix socket's holds at most {MAX_PATH_BYTES}"
    )]
    TooLong { path: String, bytes: usize },
}

impl TryFrom<PathBuf> for SocketPath {
    type Error = SocketPathError;

    fn try_from(path: PathBuf) -> Result<Self, Self::Error> {
        let bytes = path.as_os_str().len();
        if !path.is_absolute() {
            Err(SocketPathError::NotAbsolute {
                path: path.display().to_string(),
            })
        } else if path.file_name().is_none() {
            Err(SocketPathError::NoFileName {
                path: path.display().to_string(),
            })
        } else if bytes > MAX_PATH_BYTES {
            Err(SocketPathError::TooLong {
                path: path.display().to_string(),
                bytes,
            })
        } else {
            Ok(Self(path))
        }
    }
}

impl FromStr for SocketPath {
    type Err = SocketPathError;

    fn from_str(path: &str) -> Result<Self, Self::Err> {
        PathBuf::from(path).try_into()
    }
}

impl fmt::Display for SocketPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.display().fmt(f)
    }
}

impl SocketPath {
    /// The socket's directory; an absolute path always has one.
    fn dir(&self) -> &Path {
        self.0.parent().unwrap_or(Path::new("/"))
    }
}

/// Why the socket's directory is not the daemon's user's alone.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum DirFault {
    #[error("it is not a directory")]
    NotADirectory,
    #[error("it is owned by uid {owner}, not the daemon's {own}")]
    NotOwned { owner: u32, own: u32 },
    #[error("its mode {mode:o} opens it to group or others")]
    Open { mode: u32 },
}

/// What is at the socket's path before the daemon binds it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Found {
    /// A socket a daemon answers on.
    Answering,
    /// A socket nothing answers on.
    Dead,
    Nothing,
    /// A file that is not a socket.
    Other,
}

/// How the daemon may take the path.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Take {
    Bind,
    ReplaceDead,
}

#[derive(Debug, thiserror::Error)]
pub enum SocketError {
    #[error("a daemon already answers on {path}")]
    Answering { path: SocketPath },
    #[error("binding {path}")]
    Bind {
        path: SocketPath,
        #[source]
        source: io::Error,
    },
    #[error("creating the socket's directory {dir}")]
    CreateDir {
        dir: String,
        #[source]
        source: io::Error,
    },
    #[error("the socket's directory {dir} is refused")]
    Dir {
        dir: String,
        #[source]
        fault: DirFault,
    },
    #[error("reading what is at {path}")]
    Inspect {
        path: String,
        #[source]
        source: io::Error,
    },
    #[error("{path} is not a socket; it is left as it is")]
    NotASocket { path: SocketPath },
    #[error("connecting to the socket at {path} to see if a daemon answers")]
    Probe {
        path: SocketPath,
        #[source]
        source: io::Error,
    },
    #[error("removing the dead socket at {path}")]
    Remove {
        path: SocketPath,
        #[source]
        source: io::Error,
    },
}

/// The socket's directory must be a directory of the daemon's user, open to no one else.
pub fn private_dir(is_dir: bool, owner: u32, mode: u32, own: u32) -> Result<(), DirFault> {
    if !is_dir {
        Err(DirFault::NotADirectory)
    } else if owner != own {
        Err(DirFault::NotOwned { owner, own })
    } else if mode & 0o077 != 0 {
        Err(DirFault::Open {
            mode: mode & 0o7777,
        })
    } else {
        Ok(())
    }
}

/// A dead socket is replaced; a live one, or anything else, refuses the start.
pub fn take(found: Found, path: &SocketPath) -> Result<Take, SocketError> {
    match found {
        Found::Answering => Err(SocketError::Answering { path: path.clone() }),
        Found::Dead => Ok(Take::ReplaceDead),
        Found::Nothing => Ok(Take::Bind),
        Found::Other => Err(SocketError::NotASocket { path: path.clone() }),
    }
}

/// What a connect to the socket at the path says of it.
pub fn probed(connected: io::Result<()>) -> io::Result<Found> {
    match connected {
        Ok(()) => Ok(Found::Answering),
        // A listener whose backlog is full refuses a non-blocking connect with this, at once.
        Err(error) if error.kind() == ErrorKind::WouldBlock => Ok(Found::Answering),
        Err(error) if error.kind() == ErrorKind::ConnectionRefused => Ok(Found::Dead),
        // Removed since its metadata was read.
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(Found::Nothing),
        Err(error) => Err(error),
    }
}

/// Only the daemon's own user is served.
pub fn admitted(peer: u32, own: u32) -> bool {
    peer == own
}

fn inspect(path: &Path) -> impl Fn(io::Error) -> SocketError {
    let path = path.display().to_string();
    move |source| SocketError::Inspect {
        path: path.clone(),
        source,
    }
}

fn ensure_private_dir(dir: &Path, own: u32) -> Result<(), SocketError> {
    let metadata: Metadata = match fs::metadata(dir) {
        Err(error) if error.kind() == ErrorKind::NotFound => {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .map_err(|source| SocketError::CreateDir {
                    dir: dir.display().to_string(),
                    source,
                })?;
            fs::metadata(dir).map_err(inspect(dir))?
        }
        found => found.map_err(inspect(dir))?,
    };
    let mode = metadata.permissions().mode();
    private_dir(metadata.is_dir(), metadata.uid(), mode, own).map_err(|fault| SocketError::Dir {
        dir: dir.display().to_string(),
        fault,
    })
}

async fn found(path: &SocketPath) -> Result<Found, SocketError> {
    let metadata = match fs::symlink_metadata(&path.0) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Found::Nothing),
        found => found.map_err(inspect(&path.0))?,
    };
    if !metadata.file_type().is_socket() {
        return Ok(Found::Other);
    }
    probed(UnixStream::connect(&path.0).await.map(drop)).map_err(|source| SocketError::Probe {
        path: path.clone(),
        source,
    })
}

/// The listening socket, admitting only connections of the daemon's own user.
pub struct OwnUser {
    listener: UnixListener,
    own: u32,
}

/// Binds `path` for the user `own`, after checking its directory and what is at the path.
/// The process's umask sets the socket's mode.
pub async fn bind(path: &SocketPath, own: u32) -> Result<OwnUser, SocketError> {
    ensure_private_dir(path.dir(), own)?;
    if take(found(path).await?, path)? == Take::ReplaceDead {
        fs::remove_file(&path.0).map_err(|source| SocketError::Remove {
            path: path.clone(),
            source,
        })?;
    }
    let listener = UnixListener::bind(&path.0).map_err(|source| SocketError::Bind {
        path: path.clone(),
        source,
    })?;
    Ok(OwnUser { listener, own })
}

/// Removes the socket file the daemon bound, once it no longer serves on it.
pub fn remove(path: &SocketPath) -> Result<(), SocketError> {
    fs::remove_file(&path.0).map_err(|source| SocketError::Remove {
        path: path.clone(),
        source,
    })
}

impl axum::serve::Listener for OwnUser {
    type Io = UnixStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let (stream, addr) = axum::serve::Listener::accept(&mut self.listener).await;
            match stream.peer_cred() {
                Ok(peer) if admitted(peer.uid(), self.own) => return (stream, addr),
                Ok(peer) => eprintln!("walletd: refused a connection of uid {}", peer.uid()),
                Err(error) => {
                    eprintln!("walletd: refused a connection: its peer is unknown: {error}");
                }
            }
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.listener.local_addr()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path() -> SocketPath {
        "/run/user/1000/wallet/walletd.sock".parse().unwrap()
    }

    #[test]
    fn a_socket_path_fits_a_unix_socket_address() {
        let longest = format!("/{}", "s".repeat(MAX_PATH_BYTES - 1));
        assert!(longest.parse::<SocketPath>().is_ok());
        let over = format!("/{}", "s".repeat(MAX_PATH_BYTES));
        assert_eq!(
            over.parse::<SocketPath>(),
            Err(SocketPathError::TooLong {
                path: over.clone(),
                bytes: MAX_PATH_BYTES + 1
            })
        );
    }

    #[test]
    fn a_socket_path_with_no_file_name_is_refused() {
        for path in ["/", "/run/user/1000/wallet/.."] {
            assert!(matches!(
                path.parse::<SocketPath>(),
                Err(SocketPathError::NoFileName { .. })
            ));
        }
    }

    #[test]
    fn what_a_connect_says_of_the_socket() {
        let error = |kind| Err(io::Error::from(kind));
        assert_eq!(probed(Ok(())).unwrap(), Found::Answering);
        assert_eq!(
            probed(error(ErrorKind::WouldBlock)).unwrap(),
            Found::Answering
        );
        assert_eq!(
            probed(error(ErrorKind::ConnectionRefused)).unwrap(),
            Found::Dead
        );
        assert_eq!(probed(error(ErrorKind::NotFound)).unwrap(), Found::Nothing);
        assert!(probed(error(ErrorKind::PermissionDenied)).is_err());
    }

    #[test]
    fn a_relative_socket_path_is_refused() {
        assert!(matches!(
            "walletd.sock".parse::<SocketPath>(),
            Err(SocketPathError::NotAbsolute { .. })
        ));
    }

    #[test]
    fn the_socket_directory_is_the_users_alone() {
        assert_eq!(private_dir(true, 1000, 0o40_700, 1000), Ok(()));
        assert_eq!(
            private_dir(true, 1000, 0o40_750, 1000),
            Err(DirFault::Open { mode: 0o750 })
        );
        assert_eq!(
            private_dir(true, 0, 0o40_700, 1000),
            Err(DirFault::NotOwned {
                owner: 0,
                own: 1000
            })
        );
        assert_eq!(
            private_dir(false, 1000, 0o100_600, 1000),
            Err(DirFault::NotADirectory)
        );
    }

    #[test]
    fn a_socket_a_daemon_answers_on_refuses_the_start() {
        assert!(matches!(
            take(Found::Answering, &path()),
            Err(SocketError::Answering { .. })
        ));
    }

    #[test]
    fn a_socket_nothing_answers_on_is_replaced() {
        assert_eq!(take(Found::Dead, &path()).unwrap(), Take::ReplaceDead);
    }

    #[test]
    fn anything_else_at_the_path_refuses_the_start() {
        assert!(matches!(
            take(Found::Other, &path()),
            Err(SocketError::NotASocket { .. })
        ));
    }

    #[test]
    fn a_free_path_is_bound() {
        assert_eq!(take(Found::Nothing, &path()).unwrap(), Take::Bind);
    }

    #[test]
    fn a_peer_of_another_user_is_refused() {
        assert!(admitted(1000, 1000));
        assert!(!admitted(1001, 1000));
    }
}
