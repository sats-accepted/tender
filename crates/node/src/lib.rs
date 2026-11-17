//! Spec 00: the node shell. Builds and runs LDK Node as the LSP's client; the
//! configuration is pure and tested, the rest only calls LDK Node.

mod balance;
mod pay;
mod receive;
mod settings;
mod wait;

use std::panic::resume_unwind;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub use balance::{BalanceError, BalanceReport};
use ldk_node::bitcoin::Network;
pub use ldk_node::bitcoin::secp256k1::PublicKey;
use ldk_node::config::{AnchorChannelsConfig, Config};
use ldk_node::entropy::{EntropyError, NodeEntropy};
pub use ldk_node::lightning::ln::msgs::SocketAddress;
pub use ldk_node::lightning_invoice::Bolt11Invoice;
pub use ldk_node::lightning_types::payment::PaymentHash;
use ldk_node::{BuildError, Builder, ChannelDetails, Node, NodeError};
pub use pay::{PayError, Sent};
pub use receive::{ArrivalError, ReceiveError, Received};
pub use settings::{DataDir, ElectrumUrl, Lsp, Settings, SettingsError};
use tokio::runtime::{Handle, RuntimeFlavor};
use tokio::task::{JoinError, JoinHandle};
use wait::Events;
pub use wait::WaitError;

#[derive(Debug, thiserror::Error)]
pub enum StartError {
    #[error("building the node ({settings})")]
    Build {
        settings: Box<Settings>,
        #[source]
        source: BuildError,
    },
    #[error("the runtime is {flavor:?}; LDK Node needs a multi-threaded one")]
    Runtime { flavor: RuntimeFlavor },
    /// LDK Node reports every seed failure as one variant, with no cause.
    #[error("reading or creating the seed file {path}")]
    Seed {
        path: String,
        #[source]
        source: EntropyError,
    },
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
}

#[derive(Debug, thiserror::Error)]
pub enum StopError {
    #[error("stopping the node in {data_dir}")]
    Node {
        data_dir: DataDir,
        #[source]
        source: NodeError,
    },
    #[error("stopping the node in {data_dir}: the runtime shut down")]
    Shutdown {
        data_dir: DataDir,
        #[source]
        source: JoinError,
    },
}

/// LDK Node's configuration for the wallet.
pub fn config(settings: &Settings) -> Config {
    let lsp = vec![settings.lsp.node_id];
    Config {
        storage_dir_path: settings.data_dir.to_string(),
        network: Network::Regtest,
        listening_addresses: None,
        trusted_peers_0conf: lsp.clone(),
        anchor_channels_config: AnchorChannelsConfig {
            trusted_peers_no_reserve: lsp,
            enable_zero_fee_commitments: true,
            ..AnchorChannelsConfig::default()
        },
        ..Config::default()
    }
}

/// A running node. Its methods run LDK Node's blocking calls on the runtime it started on, so
/// they may be awaited from any runtime. `stop` it before that runtime shuts down: a drop only
/// begins the shutdown.
pub struct Wallet {
    data_dir: DataDir,
    lsp: PublicKey,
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

/// Builds the node from `settings` and starts it on `runtime`; blocking, it reads the seed
/// and the store from disk.
fn started(settings: &Settings, runtime: Handle) -> Result<Node, StartError> {
    let build = |source| StartError::Build {
        settings: Box::new(settings.clone()),
        source,
    };
    let seed_path = Path::new(settings.data_dir.as_ref())
        .join("seed")
        .to_string_lossy()
        .into_owned();
    let entropy =
        NodeEntropy::from_seed_path(seed_path.clone()).map_err(|source| StartError::Seed {
            path: seed_path,
            source,
        })?;
    let mut builder = Builder::from_config(config(settings));
    builder.set_runtime(runtime).map_err(build)?;
    builder
        .set_chain_source_electrum(settings.electrum_url.to_string(), None)
        // Zero-conf trust comes from `Config::trusted_peers_0conf`.
        .add_liquidity_source(
            settings.lsp.node_id,
            settings.lsp.address.clone(),
            None,
            false,
        );
    let node = builder.build_with_fs_store(entropy).map_err(build)?;
    node.start().map_err(|source| StartError::Start {
        settings: Box::new(settings.clone()),
        source,
    })?;
    Ok(node)
}

/// A spawned task's output, its panic resumed here; it fails only if its runtime shut down.
async fn joined<T>(task: JoinHandle<T>) -> Result<T, JoinError> {
    task.await.or_else(|error| match error.try_into_panic() {
        Ok(panic) => resume_unwind(panic),
        Err(error) => Err(error),
    })
}

impl Wallet {
    /// Builds the node from `settings`, creating its seed on first start, and starts it on
    /// `runtime`, which must be multi-threaded with its drivers enabled: LDK Node and the
    /// wallet's event loop run on it.
    ///
    /// # Errors
    ///
    /// The runtime is not multi-threaded or shuts down, the seed cannot be read or created, or
    /// LDK Node fails to build or start.
    pub async fn start(settings: &Settings, runtime: Handle) -> Result<Self, StartError> {
        let flavor = runtime.runtime_flavor();
        if flavor != RuntimeFlavor::MultiThread {
            return Err(StartError::Runtime { flavor });
        }
        let node = {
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
        let events = Events::start(&runtime, Arc::clone(&node));
        Ok(Self {
            data_dir: settings.data_dir.clone(),
            lsp: settings.lsp.node_id,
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

    /// Ends the event loop, and waits until it has, then stops the node.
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
mod tests {
    use super::*;

    fn settings() -> Settings {
        Settings {
            data_dir: "/wallet".parse().unwrap(),
            electrum_url: "tcp://127.0.0.1:60401".parse().unwrap(),
            lsp: Lsp {
                address: "127.0.0.1:9735".parse().unwrap(),
                node_id: "02eec7245d6b7d2ccb30380bfbe2a3648cd7a942653f5aa340edcea1f283686619"
                    .parse()
                    .unwrap(),
            },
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
    fn the_wallet_does_not_listen() {
        assert_eq!(config(&settings()).listening_addresses, None);
    }

    #[test]
    fn the_network_is_regtest() {
        assert_eq!(config(&settings()).network, Network::Regtest);
    }

    #[test]
    fn state_lives_in_the_data_dir() {
        assert_eq!(config(&settings()).storage_dir_path, "/wallet");
    }
}
