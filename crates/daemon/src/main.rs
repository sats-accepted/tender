//! Spec 01: the desktop daemon. It hosts the library, keeps its node running and serves the API
//! on a Unix socket until a signal stops it, and decides nothing.

mod api;
mod config;
mod mnemonic;
mod socket;

use std::future::IntoFuture;
use std::io;
use std::pin::pin;
use std::process::ExitCode;
use std::sync::Arc;

use config::{Command, ConfigError, Daemon, Walletd};
use rustix::fs::Mode;
use socket::{SocketError, SocketPath};
use tokio::runtime::Handle;
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::watch;
use tokio::task::JoinError;
use wallet_core::report::causes;
use wallet_node::{
    DataDir, PhraseError, ReadMnemonicError, Settings, StartError, StopError, Wallet,
    WriteMnemonicError,
};

#[derive(Debug, thiserror::Error)]
enum DaemonError {
    #[error("configuring the daemon")]
    Config(#[source] ConfigError),
    #[error("creating a wallet")]
    Create(#[source] WriteMnemonicError),
    #[error("describing the API")]
    Document(#[source] serde_json::Error),
    #[error("turning off standard input's echo")]
    Echo(#[source] io::Error),
    #[error("interrupted before the phrase was read; nothing was written")]
    Interrupted,
    #[error("listening for {signal}")]
    Listen {
        signal: &'static str,
        #[source]
        source: io::Error,
    },
    #[error("standard output is not a terminal; the words are shown only on one")]
    NotTerminal,
    #[error("the phrase given is not a mnemonic")]
    Phrase(#[source] PhraseError),
    #[error("quit before the wallet in {data_dir} had started")]
    QuitStarting { data_dir: DataDir },
    #[error("quit before the wallet in {data_dir} had stopped")]
    QuitStopping { data_dir: DataDir },
    #[error("reading the wallet's words")]
    Read(#[source] ReadMnemonicError),
    #[error("reading the phrase from standard input: the reader did not finish")]
    Reader(#[source] JoinError),
    #[error("reading the phrase from standard input")]
    ReadPhrase(#[source] io::Error),
    #[error("restoring a wallet")]
    Restore(#[source] WriteMnemonicError),
    #[error("starting a runtime to read the phrase")]
    Runtime(#[source] io::Error),
    #[error("serving the API on {socket}")]
    Serve {
        socket: SocketPath,
        #[source]
        source: io::Error,
    },
    #[error("showing the words of the wallet in {data_dir}")]
    Show {
        data_dir: DataDir,
        #[source]
        source: io::Error,
    },
    #[error("showing the words of the wallet just created in {data_dir}")]
    ShowCreated {
        data_dir: DataDir,
        #[source]
        source: io::Error,
    },
    #[error("serving the API")]
    Socket(#[source] SocketError),
    #[error("starting the wallet")]
    Start(#[source] StartError),
    #[error("stopping the wallet in {data_dir}: the API still holds it")]
    StillServed { data_dir: DataDir },
    #[error("stopping the wallet")]
    Stop(#[source] StopError),
}

/// What the daemon does once the wallet has started.
enum Then {
    Serve,
    /// A signal asked for a stop while it started.
    Stop,
}

/// How the daemon's time running the wallet ended, short of a quit.
enum Ended {
    Clean,
    /// Serving failed; the wallet still stops before the error is reported.
    Failed(DaemonError),
}

/// SIGINT and SIGTERM, listened for before the wallet starts, so none is missed.
struct Signals {
    interrupt: Signal,
    terminate: Signal,
}

impl Signals {
    fn listen() -> Result<Self, DaemonError> {
        let listen = |name, kind| {
            signal(kind).map_err(|source| DaemonError::Listen {
                signal: name,
                source,
            })
        };
        Ok(Self {
            interrupt: listen("SIGINT", SignalKind::interrupt())?,
            terminate: listen("SIGTERM", SignalKind::terminate())?,
        })
    }

    /// Resolves at the next SIGINT or SIGTERM.
    async fn next(&mut self) {
        tokio::select! {
            _ = self.interrupt.recv() => {}
            _ = self.terminate.recv() => {}
        }
    }

    /// `work`'s output, or `None` if a signal arrives first.
    async fn unless<T>(&mut self, work: impl Future<Output = T>) -> Option<T> {
        tokio::select! {
            biased;
            () = self.next() => None,
            done = work => Some(done),
        }
    }
}

/// Starts the wallet, and says what follows.
async fn start(signals: &mut Signals, settings: &Settings) -> Result<(Wallet, Then), DaemonError> {
    let mut starting = pin!(Wallet::start(settings, Handle::current()));
    if let Some(started) = signals.unless(&mut starting).await {
        return Ok((started.map_err(DaemonError::Start)?, Then::Serve));
    }
    eprintln!("walletd: stopping once started");
    let wallet = signals
        .unless(starting)
        .await
        .ok_or_else(|| DaemonError::QuitStarting {
            data_dir: settings.data_dir.clone(),
        })?
        .map_err(DaemonError::Start)?;
    Ok((wallet, Then::Stop))
}

/// Serves the API on `socket` until a signal, then until its connections have closed; an
/// error is a quit, with the socket file already removed.
async fn serve(
    signals: &mut Signals,
    settings: &Settings,
    socket: &SocketPath,
    wallet: Arc<Wallet>,
    defaults: api::Defaults,
) -> Result<Ended, DaemonError> {
    let (stop, stopping) = watch::channel(false);
    let (shared, mut released) = api::Served::new(wallet, defaults, stopping.clone());
    let router = match api::router(shared) {
        Ok(router) => router,
        Err(error) => return Ok(Ended::Failed(DaemonError::Document(error))),
    };
    let own = rustix::process::geteuid().as_raw();
    let listener = match socket::bind(socket, own).await {
        Ok(listener) => listener,
        Err(error) => return Ok(Ended::Failed(DaemonError::Socket(error))),
    };
    eprintln!("walletd: serving on {socket}");
    let server = axum::serve(listener, router).with_graceful_shutdown(async move {
        let mut stopping = stopping;
        let _ = stopping.wait_for(|stopping| *stopping).await;
    });
    let outcome = {
        let mut serving = pin!(server.into_future());
        tokio::select! {
            result = &mut serving => Some(result),
            () = signals.next() => {
                // Stops taking connections and ends every event stream, so serving drains.
                stop.send_replace(true);
                signals.unless(serving).await
            }
        }
    };
    // Ends every event stream even when serving returned on its own, so its connection ends.
    stop.send_replace(true);
    // Connection tasks can still hold a copy of the router once serving has returned.
    let outcome = match outcome {
        Some(result) => signals.unless(released.recv()).await.map(|_| result),
        None => None,
    };
    if let Err(error) = socket::remove(socket) {
        eprintln!("walletd: warning: {}", causes(&error));
    }
    match outcome {
        None => Err(DaemonError::QuitStopping {
            data_dir: settings.data_dir.clone(),
        }),
        Some(Ok(())) => Ok(Ended::Clean),
        Some(Err(source)) => Ok(Ended::Failed(DaemonError::Serve {
            socket: socket.clone(),
            source,
        })),
    }
}

/// Runs the wallet from its start until a signal stops it (spec 01, Processes).
async fn run(daemon: Daemon) -> Result<(), DaemonError> {
    let Daemon {
        settings,
        socket,
        defaults,
    } = daemon;
    let mut signals = Signals::listen()?;
    let (wallet, then) = start(&mut signals, &settings).await?;
    let wallet = Arc::new(wallet);
    let ended = match then {
        Then::Serve => {
            eprintln!("walletd: node {} running ({settings})", wallet.node_id());
            serve(
                &mut signals,
                &settings,
                &socket,
                Arc::clone(&wallet),
                defaults,
            )
            .await?
        }
        Then::Stop => Ended::Clean,
    };
    eprintln!("walletd: stopping");
    let wallet = Arc::into_inner(wallet).ok_or_else(|| DaemonError::StillServed {
        data_dir: settings.data_dir.clone(),
    })?;
    signals
        .unless(wallet.stop())
        .await
        .ok_or_else(|| DaemonError::QuitStopping {
            data_dir: settings.data_dir.clone(),
        })?
        .map_err(DaemonError::Stop)?;
    match ended {
        Ended::Clean => Ok(()),
        Ended::Failed(error) => Err(error),
    }
}

fn main() -> ExitCode {
    // The socket, and every file the node creates, are the daemon's user's alone.
    rustix::process::umask(Mode::RWXG | Mode::RWXO);
    let config = match Walletd::parse() {
        Walletd::Command(Command::Init(args)) => {
            return reported(mnemonic::init(&args.data_dir, mnemonic::stdout()));
        }
        Walletd::Command(Command::Restore(args)) => {
            return reported(
                mnemonic::phrase().and_then(|phrase| mnemonic::restore(&args.data_dir, &phrase)),
            );
        }
        Walletd::Command(Command::ShowSeed(args)) => {
            return reported(mnemonic::show_seed(&args.data_dir, mnemonic::stdout()));
        }
        Walletd::Run(config) => config,
    };
    let daemon = match config.daemon(std::env::var_os("XDG_RUNTIME_DIR").map(Into::into)) {
        Ok(daemon) => daemon,
        Err(error) => {
            eprintln!("walletd: error: {}", causes(&DaemonError::Config(error)));
            return ExitCode::FAILURE;
        }
    };
    // Multi-threaded: LDK Node and the wallet's event loop run on it.
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("walletd: error: starting a runtime: {error}");
            return ExitCode::FAILURE;
        }
    };
    let result = runtime.block_on(run(daemon));
    if let Err(error) = &result {
        report(error);
    }
    // Without dropping the runtime: what a quit left running ends with the process, as in a kill.
    std::process::exit(i32::from(result.is_err()))
}

/// Prints `error` and its causes, and the command that answers it, if one does.
fn report(error: &DaemonError) {
    eprintln!("walletd: error: {}", causes(error));
    match error {
        DaemonError::Create(
            WriteMnemonicError::Exists { .. } | WriteMnemonicError::SyncDataDir { .. },
        )
        | DaemonError::ShowCreated { .. } => {
            eprintln!("walletd: the wallet exists; `walletd show-seed` shows its words");
        }
        DaemonError::Read(ReadMnemonicError::Missing { .. })
        | DaemonError::Start(StartError::Mnemonic(ReadMnemonicError::Missing { .. })) => {
            eprintln!(
                "walletd: create a wallet with `walletd init`, or restore one with `walletd restore`"
            );
        }
        DaemonError::Restore(WriteMnemonicError::Exists { .. }) => {
            eprintln!(
                "walletd: restore into an empty data dir; `walletd show-seed` shows the wallet already there"
            );
        }
        _ => {}
    }
}

/// `result` as the process's exit code, its error printed.
fn reported(result: Result<(), DaemonError>) -> ExitCode {
    result.map_or_else(
        |error| {
            report(&error);
            ExitCode::FAILURE
        },
        |()| ExitCode::SUCCESS,
    )
}
