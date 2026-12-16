//! Spec 00: the node shell. Builds and runs LDK Node as the LSP's client; the
//! configuration is pure and tested, the rest only calls LDK Node.

mod balance;
#[cfg(test)]
mod bench;
mod channels;
mod follow;
mod invoices;
mod lock;
mod mnemonic;
mod pay;
mod receive;
mod settings;
mod store;
#[cfg(test)]
mod temp_data_dir;
mod wait;

use std::mem;
use std::panic::resume_unwind;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub use balance::{BalanceError, BalanceReport};
pub use channels::{Channel, ChannelState, ChannelsError, Commitments, Funding};
pub use follow::{FollowError, InvoiceEnd, SendEnd};
pub use invoices::{Invoice, InvoiceError, InvoiceState, RecordError};
pub use ldk_node::NodeError;
pub use ldk_node::bitcoin::secp256k1::PublicKey;
use ldk_node::config::{
    AnchorChannelsConfig, Config, EsploraResponseLimits, EsploraSyncConfig, EsploraTxSource,
};
pub use ldk_node::lightning::ln::msgs::SocketAddress;
pub use ldk_node::lightning_invoice::{Bolt11Invoice, Currency};
pub use ldk_node::lightning_types::payment::PaymentHash;
use ldk_node::{BuildError, Builder, ChannelDetails, Node};
pub use lock::LockError;
pub use mnemonic::{Mnemonic, PhraseError, ReadMnemonicError, WriteMnemonicError};
pub use pay::{Attempt, NotReason, PayError, Payment, Reason, SendState};
pub use receive::ReceiveError;
pub use settings::{
    DataDir, EsploraUrl, Lsp, NetworkDir, RgsTimeout, RgsUrl, Settings, SettingsError,
};
use store::Store;
pub use store::StoreError;
pub use tender_core::error::ErrorKind;
use tender_core::fee_limit::{MaxLiquidityFee, MaxRoutingFee};
pub use tender_core::invoice::Paid;
use tender_core::network::Network;
use tokio::runtime::{Handle, RuntimeFlavor};
use tokio::task::{JoinError, JoinHandle};
use wait::Events;
pub use wait::{
    EventsEnded, FailedBack, Next, NotFailedBack, Refusal, Subscription, Unhandled, WalletEvent,
};

#[derive(Debug, thiserror::Error)]
pub enum StartError {
    #[error("building the node ({settings})")]
    Build {
        settings: Box<Settings>,
        #[source]
        source: BuildError,
    },
    #[error(transparent)]
    Lock(LockError),
    #[error(transparent)]
    Mnemonic(ReadMnemonicError),
    #[error("the runtime is {flavor:?}; LDK Node needs a multi-threaded one")]
    Runtime { flavor: RuntimeFlavor },
    #[error("starting the node ({settings}): the runtime shut down")]
    Shutdown {
        settings: Box<Settings>,
        #[source]
        source: JoinError,
    },
    #[error("starting the node ({settings})")]
    Start {
        settings: Box<Settings>,
        #[source]
        source: NodeError,
    },
    #[error(transparent)]
    Store(StoreError),
}

#[derive(Debug, thiserror::Error)]
pub enum StopError {
    #[error("stopping the node in {data_dir}")]
    Node {
        data_dir: NetworkDir,
        #[source]
        source: NodeError,
    },
    #[error("stopping the node in {data_dir}: the runtime shut down")]
    Shutdown {
        data_dir: NetworkDir,
        #[source]
        source: JoinError,
    },
}

fn ldk_network(network: Network) -> ldk_node::bitcoin::Network {
    match network {
        Network::Regtest => ldk_node::bitcoin::Network::Regtest,
        Network::Signet => ldk_node::bitcoin::Network::Signet,
    }
}

/// LDK Node's configuration for the wallet.
fn config(settings: &Settings) -> Config {
    let lsp = vec![settings.lsp.node_id];
    Config {
        storage_dir_path: settings.dir().to_string(),
        network: ldk_network(settings.network),
        listening_addresses: None,
        trusted_peers_0conf: lsp.clone(),
        // Spec 00, Zero confirmations: the LSP's splices lock at once, the wallet's own after a
        // confirmation, bumpable until then (spec 03).
        inbound_splice_min_depth: Some(0),
        outbound_splice_min_depth: Some(1),
        // Spec 03, Zero confirmations and fee bumping: neither side's contribution joins the
        // other's splice.
        contribute_only_to_own_splices: Some(true),
        // Spec 03, Events: the on-chain sync and splice-out status events trigger the evaluation
        // of the wallet's sends.
        emit_onchain_wallet_synced_events: true,
        emit_splice_tx_status_changed_events: true,
        lsps2_max_total_lsp_fee_limit_msat: settings.max_liquidity_fee.total.map(|total| total.0),
        anchor_channels_config: AnchorChannelsConfig {
            trusted_peers_no_reserve: lsp,
            enable_zero_fee_commitments: true,
            ..AnchorChannelsConfig::default()
        },
        ..Config::default()
    }
}

/// Spec 00, Boundaries: what the wallet reads from the Esplora server is bounded wherever the
/// bound gives a payer no way to stop the sync.
fn esplora_sync_config() -> EsploraSyncConfig {
    const MIB: u32 = 1024 * 1024;
    EsploraSyncConfig {
        onchain_wallet_tx_source: EsploraTxSource::Raw,
        response_limits: EsploraResponseLimits {
            max_redirects: Some(0),
            max_raw_response_size: Some(4 * MIB),
            max_response_size: None,
            max_error_message_len: Some(512),
            max_history_prevout_bytes: Some(4 * MIB),
            max_history_page_prevout_bytes: Some(16 * MIB),
        },
        ..EsploraSyncConfig::default()
    }
}

/// A running node. Its methods run LDK Node's blocking calls on the runtime it started on, so
/// they may be awaited from any runtime. `stop` it before that runtime shuts down: a drop only
/// begins the shutdown.
pub struct Wallet {
    network: Network,
    data_dir: NetworkDir,
    store: Arc<Store>,
    lsp: PublicKey,
    max_liquidity_fee: MaxLiquidityFee,
    max_routing_fee: Option<MaxRoutingFee>,
    rgs_url: RgsUrl,
    runtime: Handle,
    node: Arc<Node>,
    events: Events,
}

/// How long a started node may take to reestablish its channel with the LSP.
const RECONNECT: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(100);

/// The wallet's channels with the LSP, once one is usable.
pub(crate) enum Channels {
    None,
    Unusable { waited: Duration },
    Usable(Vec<ChannelDetails>),
}

/// Locks the data dir, then builds the node from `settings` and starts it on `runtime`;
/// blocking, it reads the mnemonic and the store from disk. Once the store is open, the lock is
/// held until the process ends.
fn started(settings: &Settings, runtime: Handle) -> Result<(Node, Store), StartError> {
    let dir = settings.dir();
    let lock = lock::locked(&dir).map_err(StartError::Lock)?;
    let entropy = Mnemonic::read(&dir)
        .map_err(StartError::Mnemonic)?
        .entropy();
    let store = Store::open(&dir).map_err(StartError::Store)?;
    let build = |source| StartError::Build {
        settings: Box::new(settings.clone()),
        source,
    };
    // Held until the process ends: from the build on, a store write can outlive the node.
    mem::forget(lock);
    let mut builder = Builder::from_config(config(settings));
    builder.set_runtime(runtime).map_err(build)?;
    builder
        .set_chain_source_esplora(
            settings.esplora_url.to_string(),
            Some(esplora_sync_config()),
        )
        // Zero-conf trust comes from `Config::trusted_peers_0conf`.
        .add_liquidity_source(
            settings.lsp.node_id,
            settings.lsp.address.clone(),
            None,
            false,
        );
    let rgs_url = settings.rgs_url.to_string();
    match settings.rgs_timeout {
        None => builder.set_gossip_source_rgs(rgs_url),
        Some(timeout) => builder.set_gossip_source_rgs_with_timeout(rgs_url, timeout.0.get()),
    };
    let node = builder.build_with_fs_store(entropy).map_err(build)?;
    node.start().map_err(|source| StartError::Start {
        settings: Box::new(settings.clone()),
        source,
    })?;
    Ok((node, store))
}

/// A spawned task's output, its panic resumed here; it fails only if its runtime shut down.
async fn joined<T>(task: JoinHandle<T>) -> Result<T, JoinError> {
    task.await.or_else(|error| match error.try_into_panic() {
        Ok(panic) => resume_unwind(panic),
        Err(error) => Err(error),
    })
}

impl Wallet {
    /// Builds the node from `settings` and the mnemonic [`Mnemonic::create`] wrote, and starts
    /// it on `runtime`, which must be multi-threaded with its drivers enabled: LDK Node and the
    /// wallet's event loop run on it.
    ///
    /// It first locks the data dir; once it has opened the store, it holds the lock until the
    /// process ends.
    ///
    /// # Errors
    ///
    /// The runtime is not multi-threaded or shuts down, the data dir cannot be created or
    /// locked or another wallet holds it, the mnemonic is missing or not valid or the data dir
    /// holds LDK Node's raw seed, or LDK Node fails to build or start.
    pub async fn start(settings: &Settings, runtime: Handle) -> Result<Self, StartError> {
        let flavor = runtime.runtime_flavor();
        if flavor != RuntimeFlavor::MultiThread {
            return Err(StartError::Runtime { flavor });
        }
        let (node, store) = {
            let settings = settings.clone();
            let handle = runtime.clone();
            joined(runtime.spawn_blocking(move || started(&settings, handle)))
        }
        .await
        .map_err(|source| StartError::Shutdown {
            settings: Box::new(settings.clone()),
            source,
        })??;
        let node = Arc::new(node);
        let store = Arc::new(store);
        let events = Events::start(&runtime, Arc::clone(&node), Arc::clone(&store));
        Ok(Self {
            network: settings.network,
            data_dir: settings.dir(),
            store,
            lsp: settings.lsp.node_id,
            max_liquidity_fee: settings.max_liquidity_fee,
            max_routing_fee: settings.max_routing_fee,
            rgs_url: settings.rgs_url.clone(),
            runtime,
            node,
            events,
        })
    }

    /// Runs LDK Node's blocking `call` on the runtime's blocking pool, so the caller's task only
    /// awaits it; dropping the future leaves the call to finish there.
    pub(crate) async fn blocking<T: Send + 'static>(
        &self,
        call: impl FnOnce(&Node) -> T + Send + 'static,
    ) -> Result<T, JoinError> {
        let node = Arc::clone(&self.node);
        joined(self.runtime.spawn_blocking(move || call(&node))).await
    }

    /// The wallet's channels with the LSP, once one is usable or after `RECONNECT`.
    pub(crate) async fn channels(&self) -> Result<Channels, JoinError> {
        let deadline = Instant::now() + RECONNECT;
        loop {
            let channels: Vec<ChannelDetails> = self
                .node
                .list_channels()
                .into_iter()
                .filter(|channel| channel.counterparty.node_id == self.lsp)
                .collect();
            if channels.is_empty() {
                return Ok(Channels::None);
            }
            if channels.iter().any(|channel| channel.is_usable) {
                return Ok(Channels::Usable(channels));
            }
            if Instant::now() >= deadline {
                return Ok(Channels::Unusable { waited: RECONNECT });
            }
            // LDK Node raises no event when a channel becomes usable again after a restart.
            joined(self.runtime.spawn(tokio::time::sleep(POLL))).await?;
        }
    }

    pub fn node_id(&self) -> PublicKey {
        self.node.node_id()
    }

    /// Ends the event loop, then stops the node, on the runtime: once begun, it completes
    /// whether or not anyone waits for it. `None` once begun before.
    fn shut_down(&mut self) -> Option<JoinHandle<Result<Result<(), NodeError>, JoinError>>> {
        let loop_ended = self.events.end()?;
        let node = Arc::clone(&self.node);
        let runtime = self.runtime.clone();
        Some(self.runtime.spawn(async move {
            loop_ended.await;
            joined(runtime.spawn_blocking(move || node.stop())).await
        }))
    }

    /// Ends the event loop, and waits until it has, then stops the node. The data dir stays
    /// locked until the process ends.
    ///
    /// # Errors
    ///
    /// LDK Node fails to stop, or the runtime shuts down first.
    pub async fn stop(mut self) -> Result<(), StopError> {
        let Some(shutting_down) = self.shut_down() else {
            return Ok(());
        };
        let stopped = joined(shutting_down)
            .await
            .and_then(|stopped| stopped)
            .map_err(|source| StopError::Shutdown {
                data_dir: self.data_dir.clone(),
                source,
            })?;
        stopped.map_err(|source| StopError::Node {
            data_dir: self.data_dir.clone(),
            source,
        })
    }
}

impl Drop for Wallet {
    /// A wallet dropped without `stop` still ends its loop and stops its node, in the background.
    fn drop(&mut self) {
        drop(self.shut_down());
    }
}

#[cfg(test)]
pub(crate) fn cancelled() -> JoinError {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    runtime.block_on(async {
        let task = tokio::spawn(std::future::pending::<()>());
        task.abort();
        task.await.unwrap_err()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::temp_data_dir::TempDataDir;

    fn settings() -> Settings {
        Settings {
            network: Network::Regtest,
            data_dir: "/wallet".parse().unwrap(),
            esplora_url: "http://127.0.0.1:3002".parse().unwrap(),
            lsp: Lsp {
                address: "127.0.0.1:9735".parse().unwrap(),
                node_id: "02eec7245d6b7d2ccb30380bfbe2a3648cd7a942653f5aa340edcea1f283686619"
                    .parse()
                    .unwrap(),
            },
            rgs_url: "http://127.0.0.1:8080".parse().unwrap(),
            rgs_timeout: None,
            max_liquidity_fee: MaxLiquidityFee::default(),
            max_routing_fee: None,
        }
    }

    #[test]
    fn zero_conf_is_trusted_to_the_lsp_alone() {
        assert_eq!(
            config(&settings()).trusted_peers_0conf,
            vec![settings().lsp.node_id]
        );
    }

    #[test]
    fn no_on_chain_reserve_is_held_for_the_lsp() {
        let anchors = config(&settings()).anchor_channels_config;
        assert_eq!(
            anchors.trusted_peers_no_reserve,
            vec![settings().lsp.node_id]
        );
    }

    #[test]
    fn zero_fee_commitments_are_accepted() {
        assert!(
            config(&settings())
                .anchor_channels_config
                .enable_zero_fee_commitments
        );
    }

    #[test]
    fn the_on_chain_sync_takes_transactions_raw_under_bounds_no_payer_can_stop_it_with() {
        let config = esplora_sync_config();
        assert_eq!(config.onchain_wallet_tx_source, EsploraTxSource::Raw);
        assert_eq!(config.onchain_wallet_sync_concurrency, 4);
        assert_eq!(
            config.response_limits,
            EsploraResponseLimits {
                max_redirects: Some(0),
                max_raw_response_size: Some(4_194_304),
                max_response_size: None,
                max_error_message_len: Some(512),
                max_history_prevout_bytes: Some(4_194_304),
                max_history_page_prevout_bytes: Some(16_777_216),
            }
        );
    }

    #[test]
    fn a_runtime_that_is_not_multi_threaded_is_refused() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let started = runtime.block_on(Wallet::start(&settings(), runtime.handle().clone()));
        assert!(matches!(
            started,
            Err(StartError::Runtime {
                flavor: RuntimeFlavor::CurrentThread
            })
        ));
    }

    #[test]
    fn a_start_on_a_locked_data_dir_is_refused_before_the_seed_is_read() {
        let dir = TempDataDir::new("locked-start");
        let settings = Settings {
            data_dir: dir.data_dir(),
            ..settings()
        };
        let _held = lock::locked(&settings.dir()).unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread().build().unwrap();
        let started = runtime.block_on(Wallet::start(&settings, runtime.handle().clone()));
        let lock_file = settings.dir().file(lock::LOCK_FILE).display().to_string();
        assert!(
            matches!(started, Err(StartError::Lock(LockError::InUse { path })) if path == lock_file)
        );
        assert!(!settings.dir().file(store::FILE).exists());
    }

    #[test]
    fn a_data_dir_is_free_once_a_start_fails_before_the_seed_is_read() {
        let dir = TempDataDir::new("unreadable-seed");
        let settings = Settings {
            data_dir: dir.data_dir(),
            ..settings()
        };
        // The owner's alone, so the read, not the mode check, is what fails.
        std::os::unix::fs::DirBuilderExt::mode(std::fs::DirBuilder::new().recursive(true), 0o700)
            .create(settings.dir().file(mnemonic::FILE))
            .unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread().build().unwrap();
        let started = runtime.block_on(Wallet::start(&settings, runtime.handle().clone()));
        assert!(matches!(
            started,
            Err(StartError::Mnemonic(ReadMnemonicError::Read { .. }))
        ));
        assert!(lock::locked(&settings.dir()).is_ok());
    }

    #[test]
    fn a_data_dir_stays_locked_once_the_seed_is_read() {
        let dir = TempDataDir::new("seed-read");
        let settings = Settings {
            data_dir: dir.data_dir(),
            ..settings()
        };
        Mnemonic::create(&settings.dir()).unwrap();
        // A file where the store's directory belongs fails the build after the seed is read.
        std::fs::write(settings.dir().file("fs_store"), []).unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread().build().unwrap();
        let started = runtime.block_on(Wallet::start(&settings, runtime.handle().clone()));
        assert!(matches!(started, Err(StartError::Build { .. })));
        assert!(matches!(
            lock::locked(&settings.dir()),
            Err(LockError::InUse { .. })
        ));
    }

    /// A start on a wallet whose mnemonic file has `mode`, and the phrase's word pairs; its
    /// store's directory is a file, so a start that gets past the mnemonic fails at the build.
    fn started_with_mode(test: &str, mode: u32) -> (Result<Wallet, StartError>, Vec<String>) {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDataDir::new(test);
        let settings = Settings {
            data_dir: dir.data_dir(),
            ..settings()
        };
        let created = Mnemonic::create(&settings.dir()).unwrap();
        let words: Vec<&str> = created.words().collect();
        let pairs = words.windows(2).map(|pair| pair.join(" ")).collect();
        std::fs::set_permissions(
            settings.dir().file(mnemonic::FILE),
            std::fs::Permissions::from_mode(mode),
        )
        .unwrap();
        std::fs::write(settings.dir().file("fs_store"), []).unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread().build().unwrap();
        let started = runtime.block_on(Wallet::start(&settings, runtime.handle().clone()));
        (started, pairs)
    }

    /// Asserts `started` refused a mnemonic of `mode`, naming the file and the mode and no part
    /// of the phrase.
    fn assert_refused_as_unprotected(
        (started, pairs): (Result<Wallet, StartError>, Vec<String>),
        mode: u32,
    ) {
        let error = match started {
            Err(StartError::Mnemonic(error)) => error,
            other => panic!("not refused for its mnemonic: {:?}", other.err()),
        };
        let shown = tender_core::report::causes(&error);
        let ReadMnemonicError::Unprotected { path, mode: found } = &error else {
            panic!("not refused as unprotected: {shown}");
        };
        assert_eq!(*found, mode);
        assert!(shown.contains(path.as_str()), "{shown}");
        assert!(path.ends_with(mnemonic::FILE), "{path}");
        let rest = shown.replace(path.as_str(), "");
        assert!(rest.contains(&format!("{mode:04o}")), "{rest}");
        assert!(pairs.iter().all(|pair| !shown.contains(pair.as_str())));
    }

    #[test]
    fn a_start_takes_a_mnemonic_with_mode_0400() {
        let (started, _) = started_with_mode("mode-owner-read", 0o400);
        assert!(matches!(started, Err(StartError::Build { .. })));
    }

    #[test]
    fn a_start_refuses_a_mnemonic_with_mode_0440() {
        assert_refused_as_unprotected(started_with_mode("mode-group-read", 0o440), 0o440);
    }

    #[test]
    fn a_start_refuses_a_mnemonic_with_mode_0404() {
        assert_refused_as_unprotected(started_with_mode("mode-other-read", 0o404), 0o404);
    }

    #[test]
    fn a_start_refuses_a_mnemonic_with_mode_0620() {
        assert_refused_as_unprotected(started_with_mode("mode-group-write", 0o620), 0o620);
    }

    #[test]
    fn a_start_with_no_mnemonic_makes_none_and_leaves_the_data_dir_to_create_one_in() {
        let dir = TempDataDir::new("no-mnemonic");
        let settings = Settings {
            data_dir: dir.data_dir(),
            ..settings()
        };
        let runtime = tokio::runtime::Builder::new_multi_thread().build().unwrap();
        let started = runtime.block_on(Wallet::start(&settings, runtime.handle().clone()));
        assert!(matches!(
            started,
            Err(StartError::Mnemonic(ReadMnemonicError::Missing { .. }))
        ));
        assert!(!settings.dir().file(mnemonic::FILE).exists());
        assert!(Mnemonic::create(&settings.dir()).is_ok());
    }

    #[test]
    fn a_start_on_a_data_dir_holding_a_raw_seed_is_refused() {
        let dir = TempDataDir::new("raw-seed");
        let settings = Settings {
            data_dir: dir.data_dir(),
            ..settings()
        };
        std::fs::create_dir_all(settings.dir()).unwrap();
        std::fs::write(settings.dir().file("seed"), [7; 64]).unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread().build().unwrap();
        let started = runtime.block_on(Wallet::start(&settings, runtime.handle().clone()));
        assert!(matches!(
            started,
            Err(StartError::Mnemonic(ReadMnemonicError::RawSeed { .. }))
        ));
    }

    /// Every file under `dir`, its subdirectories' included.
    fn files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .flat_map(|path| {
                if path.is_dir() {
                    files(&path)
                } else {
                    vec![path]
                }
            })
            .collect()
    }

    #[test]
    fn no_file_but_the_mnemonic_holds_the_phrase_or_a_key_once_the_node_is_built() {
        let dir = TempDataDir::new("secret-on-disk");
        let settings = Settings {
            data_dir: dir.data_dir(),
            // Nothing listens there.
            esplora_url: "http://127.0.0.1:1".parse().unwrap(),
            ..settings()
        };
        let created = Mnemonic::create(&settings.dir()).unwrap();
        let words: Vec<&str> = created.words().collect();
        let seed = ldk_node::bip39::Mnemonic::parse(words.join(" "))
            .unwrap()
            .to_seed("");
        let hex = |bytes: &[u8]| -> Vec<u8> {
            bytes
                .iter()
                .flat_map(|byte| format!("{byte:02x}").into_bytes())
                .collect()
        };
        let master =
            ldk_node::bitcoin::bip32::Xpriv::new_master(ldk_node::bitcoin::Network::Regtest, &seed)
                .unwrap();
        let keys_seed = master.private_key.secret_bytes();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            // No chain source answers, so the start fails once the build has written its files.
            let started = Wallet::start(&settings, runtime.handle().clone()).await;
            assert!(matches!(
                started,
                Err(StartError::Start {
                    source: NodeError::ConnectionFailed,
                    ..
                })
            ));
        });
        let secrets: Vec<Vec<u8>> = words
            .windows(2)
            .map(|pair| pair.join(" ").into_bytes())
            .chain([
                seed.to_vec(),
                hex(&seed),
                keys_seed.to_vec(),
                hex(&keys_seed),
                master.to_string().into_bytes(),
            ])
            .collect();
        let leaks: Vec<_> = files(settings.dir().as_ref())
            .into_iter()
            .filter(|path| path != &settings.dir().file(mnemonic::FILE))
            .filter(|path| {
                let bytes = std::fs::read(path).unwrap();
                secrets.iter().any(|secret| {
                    bytes
                        .windows(secret.len())
                        .any(|window| window == secret.as_slice())
                })
            })
            .collect();
        assert!(settings.dir().file("ldk_node.log").exists(), "the node ran");
        assert_eq!(leaks, Vec::<std::path::PathBuf>::new());
    }

    #[test]
    fn a_wallets_files_all_live_in_its_networks_directory() {
        let dir = TempDataDir::new("network-files");
        let settings = Settings {
            network: Network::Signet,
            data_dir: dir.data_dir(),
            // Nothing listens there.
            esplora_url: "http://127.0.0.1:1".parse().unwrap(),
            ..settings()
        };
        Mnemonic::create(&settings.dir()).unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            // No chain source answers, so the start fails once the build has written its files.
            let started = Wallet::start(&settings, runtime.handle().clone()).await;
            assert!(matches!(
                started,
                Err(StartError::Start {
                    source: NodeError::ConnectionFailed,
                    ..
                })
            ));
        });
        let signet = settings.dir();
        let written = files(std::path::Path::new(dir.data_dir().as_ref()));
        for name in [lock::LOCK_FILE, mnemonic::FILE, store::FILE, "ldk_node.log"] {
            assert!(written.contains(&signet.file(name)), "{name}: {written:?}");
        }
        assert!(
            written
                .iter()
                .any(|path| path.starts_with(signet.file("fs_store")))
        );
        assert!(
            written.iter().all(|path| path.starts_with(&signet)),
            "{written:?}"
        );
        let top: Vec<_> = std::fs::read_dir(dir.data_dir().as_ref())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(top, ["signet"]);
    }

    #[test]
    fn a_lock_on_one_networks_directory_leaves_anothers_free() {
        let dir = TempDataDir::new("network-locks");
        let _regtest = lock::locked(&dir.data_dir().network_dir(Network::Regtest)).unwrap();
        assert!(lock::locked(&dir.data_dir().network_dir(Network::Signet)).is_ok());
    }

    #[test]
    fn the_wallet_does_not_listen() {
        assert_eq!(config(&settings()).listening_addresses, None);
    }

    fn on(network: Network) -> Config {
        config(&Settings {
            network,
            ..settings()
        })
    }

    #[test]
    fn regtest_runs_ldk_node_on_regtest_in_its_own_directory() {
        let config = on(Network::Regtest);
        assert_eq!(config.network, ldk_node::bitcoin::Network::Regtest);
        assert_eq!(config.storage_dir_path, "/wallet/regtest");
    }

    #[test]
    fn signet_runs_ldk_node_on_signet_in_its_own_directory() {
        let config = on(Network::Signet);
        assert_eq!(config.network, ldk_node::bitcoin::Network::Signet);
        assert_eq!(config.storage_dir_path, "/wallet/signet");
    }

    #[test]
    fn the_lsps_splices_lock_at_once_and_the_wallets_own_after_a_confirmation() {
        let cfg = config(&settings());
        assert_eq!(cfg.inbound_splice_min_depth, Some(0));
        assert_eq!(cfg.outbound_splice_min_depth, Some(1));
    }

    #[test]
    fn the_wallets_contributions_join_only_its_own_splices() {
        assert_eq!(
            config(&settings()).contribute_only_to_own_splices,
            Some(true)
        );
    }

    #[test]
    fn the_sync_and_splice_status_events_are_on() {
        let cfg = config(&settings());
        assert!(cfg.emit_onchain_wallet_synced_events);
        assert!(cfg.emit_splice_tx_status_changed_events);
    }
}
