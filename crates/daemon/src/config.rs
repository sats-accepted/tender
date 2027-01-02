//! Spec 01, Boundaries & constraints: the daemon's configuration, from flags or their environment
//! variables.

use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;

use clap::{ArgAction, Args, FromArgMatches, Subcommand};
use tender_api::default_socket;
use tender_core::amount::{Msat, Ppm};
use tender_core::fee_limit::{MaxLiquidityFee, MaxRoutingFee};
use tender_core::network::Network;
use tender_node::{
    DataDir, EsploraLimits, EsploraUrl, LightningSyncInterval, LogSink, Lsp, MaxCloseFeeRate,
    MaxOnchainSendFeeRate, MaxSpliceInFeeRate, MaxSpliceInFeeShare, MaxSweepFeeRate,
    MaxSweepFeeShare, NetworkDir, NetworkGraphCapacity, OnchainSyncInterval, PublicKey, RgsUrl,
    Settings, SocketAddress, StuckSendAfter, ToSelfDelay,
};

use crate::socket::{SocketPath, SocketPathError};

/// What the daemon's binary is asked to do: run the wallet, or one of its commands.
#[derive(Debug)]
pub enum Tenderd {
    Command(Command),
    Run(Box<Config>),
}

impl Tenderd {
    /// Parses `args`, the binary's name first. A command named first is parsed on its own, so
    /// the daemon's flags and their environment variables are neither needed nor read for it.
    fn try_parse_from<T: Into<OsString>>(
        args: impl IntoIterator<Item = T>,
    ) -> Result<Self, clap::Error> {
        let args: Vec<OsString> = args.into_iter().map(Into::into).collect();
        let named = args
            .get(1)
            .and_then(|first| first.to_str())
            .is_some_and(Command::has_subcommand);
        if named {
            let mut commands = Command::augment_subcommands(clap::Command::new("tenderd"));
            return commands
                .try_get_matches_from_mut(args)
                .and_then(|matches| Command::from_arg_matches(&matches))
                .map(Self::Command)
                .map_err(|error| error.format(&mut commands));
        }
        // The about comes last: augmenting takes the enum's doc comment as one.
        let mut cli = Command::augment_subcommands(Config::augment_args(
            clap::Command::new("tenderd")
                .args_conflicts_with_subcommands(true)
                .subcommand_negates_reqs(true),
        ))
        .about("The wallet's daemon: runs its node and serves its API until a signal");
        let matches = cli.try_get_matches_from_mut(args)?;
        match matches.subcommand() {
            Some(_) => Command::from_arg_matches(&matches).map(Self::Command),
            None => Config::from_arg_matches(&matches).map(|config| Self::Run(Box::new(config))),
        }
        .map_err(|error| error.format(&mut cli))
    }

    /// Parses the process's arguments, exiting with clap's message if they do not parse.
    pub fn parse() -> Self {
        Self::try_parse_from(std::env::args_os()).unwrap_or_else(|error| error.exit())
    }
}

/// What the daemon's binary does instead of running the wallet (spec 02).
#[derive(Debug, Eq, PartialEq, Subcommand)]
pub enum Command {
    /// Create a wallet in the data dir and show its words
    Init(DataDirArgs),
    /// Restore a wallet into the data dir from its words, read from standard input
    Restore(DataDirArgs),
    /// Show the words of the wallet in the data dir, on a terminal only
    ShowSeed(DataDirArgs),
}

/// The network and data dir a command acts on.
#[derive(Args, Debug, Eq, PartialEq)]
pub struct DataDirArgs {
    /// The network the wallet runs on: regtest or signet
    #[arg(long, env = "TENDER_NETWORK")]
    pub network: Network,
    /// Directory holding a directory for each network's wallet
    #[arg(long, env = "TENDER_DATA_DIR")]
    pub data_dir: DataDir,
}

impl DataDirArgs {
    /// The directory of the wallet the command acts on.
    pub fn dir(&self) -> NetworkDir {
        self.data_dir.network_dir(self.network)
    }
}

#[derive(Args, Debug)]
pub struct Config {
    /// The network the wallet runs on: regtest or signet
    #[arg(long, env = "TENDER_NETWORK")]
    network: Network,
    /// Directory holding a directory for each network's wallet
    #[arg(long, env = "TENDER_DATA_DIR")]
    data_dir: DataDir,
    /// Esplora server the node syncs from, as its API's base URL: http(s)://host[:port][/path]
    #[arg(long, env = "TENDER_ESPLORA_URL")]
    esplora_url: EsploraUrl,
    /// The LSP's Lightning address, host:port
    #[arg(long, env = "TENDER_LSP_ADDRESS")]
    lsp_address: SocketAddress,
    /// The LSP's node ID
    #[arg(long, env = "TENDER_LSP_NODE_ID")]
    lsp_node_id: PublicKey,
    /// Rapid Gossip Sync server the node takes its view of the network from, as `https://host/path`
    #[arg(long, env = "TENDER_RGS_URL")]
    rgs_url: RgsUrl,
    /// The nodes a new network graph reserves room for, with --graph-capacity-channels
    /// [default: LDK's, none on regtest and signet]
    #[arg(
        long,
        env = "TENDER_GRAPH_CAPACITY_NODES",
        requires = "graph_capacity_channels"
    )]
    graph_capacity_nodes: Option<usize>,
    /// The channels a new network graph reserves room for, with --graph-capacity-nodes
    /// [default: LDK's, none on regtest and signet]
    #[arg(
        long,
        env = "TENDER_GRAPH_CAPACITY_CHANNELS",
        requires = "graph_capacity_nodes"
    )]
    graph_capacity_channels: Option<usize>,
    /// The most the LSP may charge for inbound liquidity on one receive, in millisatoshis; it only
    /// tightens --max-liquidity-fee-ppm [default: none]
    #[arg(long, env = "TENDER_MAX_LIQUIDITY_FEE_MSAT")]
    max_liquidity_fee_msat: Option<u64>,
    /// The most the LSP may charge for inbound liquidity on one receive, in parts per million of
    /// its amount [default: 20000, which is 2%]
    #[arg(long, env = "TENDER_MAX_LIQUIDITY_FEE_PPM")]
    max_liquidity_fee_ppm: Option<u32>,
    /// The most a send pays in routing fees, in millisatoshis, for a request that names no
    /// limit [default: 1% of the amount plus 50 sat]
    #[arg(long, env = "TENDER_MAX_ROUTING_FEE_MSAT")]
    max_routing_fee_msat: Option<u64>,
    /// The highest on-chain fee rate an automatic splice-in bids, in whole sat/vB [default: 25]
    #[arg(long, env = "TENDER_MAX_SPLICE_IN_FEE_RATE_SAT_PER_VB")]
    max_splice_in_fee_rate_sat_per_vb: Option<MaxSpliceInFeeRate>,
    /// The highest on-chain fee rate a send that names none bids, in whole sat/vB [default: 15]
    #[arg(long, env = "TENDER_MAX_ONCHAIN_SEND_FEE_RATE_SAT_PER_VB")]
    max_onchain_send_fee_rate_sat_per_vb: Option<MaxOnchainSendFeeRate>,
    // Replaced by the two limits above; still parsed so that setting it is refused, not ignored.
    #[arg(
        long = "max-onchain-fee-rate-sat-per-vb",
        env = "TENDER_MAX_ONCHAIN_FEE_RATE_SAT_PER_VB",
        hide = true
    )]
    removed_max_onchain_fee_rate: Option<OsString>,
    /// The largest share of a splice-in's coins its fee may take, in whole percent (1..=99)
    /// [default: 30]
    #[arg(long, env = "TENDER_MAX_SPLICE_IN_FEE_PERCENT")]
    max_splice_in_fee_percent: Option<MaxSpliceInFeeShare>,
    /// The highest on-chain fee rate automatic closed-channel sweeps pay, in whole sat/vB; also
    /// caps fee bumps of a broadcast sweep. A sweep over the limit waits for fees to fall rather
    /// than paying; raising the limit takes a restart [default: 25]
    #[arg(long, env = "TENDER_MAX_SWEEP_FEE_RATE_SAT_PER_VB")]
    max_sweep_fee_rate_sat_per_vb: Option<MaxSweepFeeRate>,
    /// The largest share of a new closed-channel sweep's input value its fee may take, in whole
    /// percent (1..=99); applies only to new sweeps, not fee bumps of a broadcast sweep. A sweep
    /// over the limit waits for fees to fall rather than paying; raising the limit takes a restart
    /// [default: 30]
    #[arg(long, env = "TENDER_MAX_SWEEP_FEE_PERCENT")]
    max_sweep_fee_percent: Option<MaxSweepFeeShare>,
    /// The highest fee rate the wallet's own force-close and its claims pay, in whole sat/vB
    /// [default: 25]
    #[arg(long, env = "TENDER_MAX_CLOSE_FEE_RATE_SAT_PER_VB")]
    max_close_fee_rate_sat_per_vb: Option<MaxCloseFeeRate>,
    /// Hold a force-close and its claims to --max-close-fee-rate-sat-per-vb even when HTLCs to the
    /// wallet are at stake; the variable takes true or false
    #[arg(
        long = "no-close-fee-above-limit",
        env = "TENDER_ALLOW_CLOSE_FEE_ABOVE_LIMIT",
        action = ArgAction::SetFalse
    )]
    allow_close_fee_above_limit: bool,
    /// Seconds a send may be in flight before the balance shows it as `outgoing` [default: 60]
    #[arg(long, env = "TENDER_STUCK_SEND_AFTER_SECS")]
    stuck_send_after_secs: Option<u64>,
    /// Seconds between background syncs of the Lightning wallet, at least 10 [default: LDK Node's 30]
    #[arg(long, env = "TENDER_LIGHTNING_SYNC_INTERVAL_SECS")]
    lightning_sync_interval_secs: Option<LightningSyncInterval>,
    /// Seconds between background syncs of the on-chain wallet, at least 10 [default: LDK Node's 80]
    #[arg(long, env = "TENDER_ONCHAIN_SYNC_INTERVAL_SECS")]
    onchain_sync_interval_secs: Option<OnchainSyncInterval>,
    /// Unix socket the API is served on [default: `$XDG_RUNTIME_DIR/tender/<network>/tenderd.sock`]
    #[arg(long, env = "TENDER_SOCKET")]
    socket: Option<SocketPath>,
}

/// What the daemon runs: the wallet, its data dir, and the socket it serves the API on.
#[derive(Debug, Eq, PartialEq)]
pub struct Daemon {
    pub data_dir: DataDir,
    pub settings: Settings,
    pub socket: SocketPath,
}

impl Daemon {
    /// The directory of the configured network's wallet.
    pub fn dir(&self) -> NetworkDir {
        self.data_dir.network_dir(self.settings.network)
    }
}

#[derive(Debug, Eq, PartialEq, thiserror::Error)]
pub enum ConfigError {
    #[error("the default socket path is refused; name one with --socket")]
    DefaultSocket(#[source] SocketPathError),
    #[error("no --socket is given and XDG_RUNTIME_DIR, under which it defaults, is unset")]
    NoSocket,
    #[error(
        "--max-onchain-fee-rate-sat-per-vb and TENDER_MAX_ONCHAIN_FEE_RATE_SAT_PER_VB are \
         removed; set --max-splice-in-fee-rate-sat-per-vb \
         (TENDER_MAX_SPLICE_IN_FEE_RATE_SAT_PER_VB) and \
         --max-onchain-send-fee-rate-sat-per-vb \
         (TENDER_MAX_ONCHAIN_SEND_FEE_RATE_SAT_PER_VB) instead"
    )]
    RemovedOnchainFeeRateLimit,
}

impl Config {
    /// The daemon `config` describes, its socket defaulting under `runtime_dir`, the value of
    /// `XDG_RUNTIME_DIR`.
    pub fn daemon(self, runtime_dir: Option<PathBuf>) -> Result<Daemon, ConfigError> {
        if self.removed_max_onchain_fee_rate.is_some() {
            return Err(ConfigError::RemovedOnchainFeeRateLimit);
        }
        let socket = match (self.socket, runtime_dir) {
            (Some(socket), _) => socket,
            (None, Some(dir)) => dir
                .join(default_socket(self.network))
                .try_into()
                .map_err(ConfigError::DefaultSocket)?,
            (None, None) => return Err(ConfigError::NoSocket),
        };
        Ok(Daemon {
            data_dir: self.data_dir,
            settings: Settings {
                network: self.network,
                esplora_url: self.esplora_url,
                esplora_limits: EsploraLimits::default(),
                lightning_sync_interval: self.lightning_sync_interval_secs,
                onchain_sync_interval: self.onchain_sync_interval_secs,
                log: LogSink::default(),
                lsp: Lsp {
                    address: self.lsp_address,
                    node_id: self.lsp_node_id,
                },
                rgs_url: self.rgs_url,
                rgs_timeout: None,
                rgs_limits: tender_node::RgsLimits::default(),
                network_graph_capacity: self
                    .graph_capacity_nodes
                    .zip(self.graph_capacity_channels)
                    .map(|(nodes, channels)| NetworkGraphCapacity { nodes, channels }),
                persist_network_graph: true,
                our_to_self_delay: ToSelfDelay::default(),
                max_liquidity_fee: MaxLiquidityFee {
                    proportional: self
                        .max_liquidity_fee_ppm
                        .map_or(MaxLiquidityFee::default().proportional, Ppm),
                    total: self.max_liquidity_fee_msat.map(Msat),
                },
                max_routing_fee: self
                    .max_routing_fee_msat
                    .map(|msat| MaxRoutingFee(Msat(msat))),
                max_splice_in_fee_rate: self.max_splice_in_fee_rate_sat_per_vb.unwrap_or_default(),
                max_onchain_send_fee_rate: self
                    .max_onchain_send_fee_rate_sat_per_vb
                    .unwrap_or_default(),
                max_splice_in_fee_share: self.max_splice_in_fee_percent.unwrap_or_default(),
                max_sweep_fee_rate: self.max_sweep_fee_rate_sat_per_vb.unwrap_or_default(),
                max_sweep_fee_share: self.max_sweep_fee_percent.unwrap_or_default(),
                max_close_fee_rate: self.max_close_fee_rate_sat_per_vb.unwrap_or_default(),
                allow_close_fee_above_limit: self.allow_close_fee_above_limit,
                max_activity_entries: tender_node::MaxActivityEntries::default(),
                stuck_send_after: self
                    .stuck_send_after_secs
                    .map_or_else(StuckSendAfter::default, |secs| {
                        StuckSendAfter(Duration::from_secs(secs))
                    }),
            },
            socket,
        })
    }
}

#[cfg(test)]
mod tests {
    use clap::error::ErrorKind;

    use super::*;

    const NODE_ID: &str = "02eec7245d6b7d2ccb30380bfbe2a3648cd7a942653f5aa340edcea1f283686619";

    fn tenderd(args: &[&str]) -> Result<Tenderd, clap::Error> {
        Tenderd::try_parse_from(std::iter::once("tenderd").chain(args.iter().copied()))
    }

    fn parsed(args: &[&str]) -> Result<Config, clap::Error> {
        tenderd(args).map(|tenderd| match tenderd {
            Tenderd::Command(command) => panic!("parsed as {command:?}"),
            Tenderd::Run(config) => *config,
        })
    }

    fn command(args: &[&str]) -> Command {
        match tenderd(args).unwrap() {
            Tenderd::Command(command) => command,
            Tenderd::Run(config) => panic!("parsed as running {config:?}"),
        }
    }

    fn required() -> Vec<String> {
        vec![
            "--network=regtest".to_string(),
            "--data-dir=/wallet".to_string(),
            "--esplora-url=http://127.0.0.1:3002".to_string(),
            "--lsp-address=127.0.0.1:9735".to_string(),
            format!("--lsp-node-id={NODE_ID}"),
            "--rgs-url=http://127.0.0.1:8080".to_string(),
        ]
    }

    fn with(extra: &[&str]) -> Config {
        let args: Vec<String> = required();
        let args: Vec<&str> = args
            .iter()
            .map(String::as_str)
            .chain(extra.iter().copied())
            .collect();
        parsed(&args).unwrap()
    }

    #[test]
    fn flags_name_the_network_the_data_dir_the_peers_the_fee_limits_and_the_graph_room() {
        let daemon = with(&[
            "--socket=/run/tenderd.sock",
            "--max-liquidity-fee-msat=1000000",
            "--max-liquidity-fee-ppm=50000",
            "--max-routing-fee-msat=5000",
            "--max-splice-in-fee-rate-sat-per-vb=12",
            "--max-onchain-send-fee-rate-sat-per-vb=9",
            "--max-splice-in-fee-percent=15",
            "--max-sweep-fee-rate-sat-per-vb=30",
            "--max-sweep-fee-percent=20",
            "--max-close-fee-rate-sat-per-vb=40",
            "--no-close-fee-above-limit",
            "--stuck-send-after-secs=90",
            "--graph-capacity-nodes=1000",
            "--graph-capacity-channels=4000",
            "--lightning-sync-interval-secs=11",
            "--onchain-sync-interval-secs=10",
        ])
        .daemon(None)
        .unwrap();
        assert_eq!(daemon.data_dir, "/wallet".parse().unwrap());
        assert_eq!(
            daemon.settings,
            Settings {
                network: Network::Regtest,
                esplora_url: "http://127.0.0.1:3002".parse().unwrap(),
                esplora_limits: EsploraLimits::default(),
                lightning_sync_interval: Some(LightningSyncInterval::new(11).unwrap()),
                onchain_sync_interval: Some(OnchainSyncInterval::new(10).unwrap()),
                log: LogSink::default(),
                lsp: Lsp {
                    address: "127.0.0.1:9735".parse().unwrap(),
                    node_id: NODE_ID.parse().unwrap(),
                },
                rgs_url: "http://127.0.0.1:8080".parse().unwrap(),
                rgs_timeout: None,
                rgs_limits: tender_node::RgsLimits::default(),
                network_graph_capacity: Some(NetworkGraphCapacity {
                    nodes: 1000,
                    channels: 4000,
                }),
                persist_network_graph: true,
                our_to_self_delay: ToSelfDelay::default(),
                max_liquidity_fee: MaxLiquidityFee {
                    proportional: Ppm(50_000),
                    total: Some(Msat(1_000_000)),
                },
                max_routing_fee: Some(MaxRoutingFee(Msat(5_000))),
                max_splice_in_fee_rate: "12".parse().unwrap(),
                max_onchain_send_fee_rate: "9".parse().unwrap(),
                max_splice_in_fee_share: "15".parse().unwrap(),
                max_sweep_fee_rate: "30".parse().unwrap(),
                max_sweep_fee_share: "20".parse().unwrap(),
                max_close_fee_rate: "40".parse().unwrap(),
                allow_close_fee_above_limit: false,
                max_activity_entries: tender_node::MaxActivityEntries::default(),
                stuck_send_after: StuckSendAfter(Duration::from_secs(90)),
            }
        );
    }

    /// The settings `required()` names, but with `--network` replaced by `network`.
    fn on_network(network: &str) -> Result<Config, clap::Error> {
        let args: Vec<String> = required()
            .into_iter()
            .map(|arg| {
                if arg.starts_with("--network=") {
                    format!("--network={network}")
                } else {
                    arg
                }
            })
            .collect();
        parsed(&args.iter().map(String::as_str).collect::<Vec<_>>())
    }

    #[test]
    fn signet_is_a_network_the_daemon_runs_on() {
        let daemon = on_network("signet")
            .unwrap()
            .daemon(Some("/run/user/1000".into()))
            .unwrap();
        assert_eq!(daemon.settings.network, Network::Signet);
        assert_eq!(
            daemon.socket,
            "/run/user/1000/tender/signet/tenderd.sock".parse().unwrap()
        );
    }

    #[test]
    fn a_network_the_wallet_does_not_run_on_is_refused_naming_it() {
        let refused = on_network("testnet").err().unwrap();
        assert_eq!(refused.kind(), ErrorKind::ValueValidation);
        assert!(
            refused.to_string().contains("\"testnet\" is not a network"),
            "{refused}"
        );
    }

    #[test]
    fn onchain_sync_interval_defaults_to_none_and_refuses_values_below_ldk_nodes_minimum() {
        let daemon = with(&["--socket=/run/tenderd.sock"]).daemon(None).unwrap();
        assert_eq!(daemon.settings.onchain_sync_interval, None);
        let mut args = required();
        args.push("--onchain-sync-interval-secs=9".to_string());
        let refused = parsed(&args.iter().map(String::as_str).collect::<Vec<_>>())
            .err()
            .unwrap();
        assert_eq!(refused.kind(), ErrorKind::ValueValidation);
        assert!(
            refused
                .to_string()
                .contains("below LDK Node's 10 s minimum")
        );
    }

    fn lightning_sync_interval(flags: &[&str]) -> Result<Option<u64>, ErrorKind> {
        let mut args = required();
        args.extend(flags.iter().map(ToString::to_string));
        args.push("--socket=/run/tenderd.sock".to_string());
        let config = parsed(&args.iter().map(String::as_str).collect::<Vec<_>>())
            .map_err(|error| error.kind())?;
        let settings = config.daemon(None).unwrap().settings;
        Ok(settings
            .lightning_sync_interval
            .map(LightningSyncInterval::secs))
    }

    #[test]
    #[ignore = "run by printed_under in a process of its own"]
    fn print_lightning_sync_interval() {
        use std::io::Write;

        let flags = std::env::var(CHILD_FLAGS).unwrap_or_default();
        let flags: Vec<&str> = flags.split_whitespace().collect();
        let interval = lightning_sync_interval(&flags);
        writeln!(std::io::stdout(), "lightning sync: {interval:?}").unwrap();
    }

    #[test]
    fn lightning_sync_interval_defaults_to_none_and_refuses_values_below_ldk_nodes_minimum() {
        assert_eq!(lightning_sync_interval(&[]), Ok(None));
        assert_eq!(
            lightning_sync_interval(&["--lightning-sync-interval-secs=10"]),
            Ok(Some(10))
        );
        assert_eq!(
            lightning_sync_interval(&["--lightning-sync-interval-secs=9"]),
            Err(ErrorKind::ValueValidation)
        );
    }

    #[test]
    fn the_lightning_sync_interval_variable_is_read_and_a_flag_overrides_it() {
        let under = |value, flags| {
            printed_under(
                "print_lightning_sync_interval",
                "lightning sync: ",
                &[(LIGHTNING_VAR, value)],
                flags,
            )
        };
        assert_eq!(under("15", ""), "Ok(Some(15))");
        assert_eq!(
            under("15", "--lightning-sync-interval-secs=20"),
            "Ok(Some(20))"
        );
        assert_eq!(under("9", ""), "Err(ValueValidation)");
    }

    #[test]
    fn the_network_is_required() {
        let args = required();
        let without: Vec<&str> = args
            .iter()
            .map(String::as_str)
            .filter(|arg| !arg.starts_with("--network="))
            .collect();
        assert_eq!(
            parsed(&without).err().unwrap().kind(),
            ErrorKind::MissingRequiredArgument
        );
    }

    #[test]
    fn a_graph_capacity_names_both_nodes_and_channels() {
        let args = required();
        for flag in [
            "--graph-capacity-nodes=1000",
            "--graph-capacity-channels=4000",
        ] {
            let with_one: Vec<&str> = args.iter().map(String::as_str).chain([flag]).collect();
            assert_eq!(
                parsed(&with_one).err().unwrap().kind(),
                ErrorKind::MissingRequiredArgument
            );
        }
    }

    #[test]
    fn no_graph_capacity_flag_leaves_ldks_default() {
        let daemon = with(&["--socket=/run/tenderd.sock"]).daemon(None).unwrap();
        assert_eq!(daemon.settings.network_graph_capacity, None);
    }

    #[test]
    fn no_fee_limit_flag_leaves_the_librarys_defaults() {
        let daemon = with(&["--socket=/run/tenderd.sock"]).daemon(None).unwrap();
        assert_eq!(
            daemon.settings.max_liquidity_fee,
            MaxLiquidityFee::default()
        );
        assert_eq!(daemon.settings.max_routing_fee, None);
    }

    #[test]
    fn a_total_alone_keeps_the_default_proportional_limit() {
        let daemon = with(&[
            "--socket=/run/tenderd.sock",
            "--max-liquidity-fee-msat=1000000",
        ])
        .daemon(None)
        .unwrap();
        assert_eq!(
            daemon.settings.max_liquidity_fee,
            MaxLiquidityFee {
                total: Some(Msat(1_000_000)),
                ..MaxLiquidityFee::default()
            }
        );
    }

    #[test]
    fn the_socket_defaults_under_the_runtime_dir_in_the_networks_directory() {
        let daemon = with(&[]).daemon(Some("/run/user/1000".into())).unwrap();
        assert_eq!(
            daemon.socket,
            "/run/user/1000/tender/regtest/tenderd.sock"
                .parse()
                .unwrap()
        );
    }

    #[test]
    fn a_named_socket_overrides_the_default() {
        let daemon = with(&["--socket=/tmp/w.sock"])
            .daemon(Some("/run/user/1000".into()))
            .unwrap();
        assert_eq!(daemon.socket, "/tmp/w.sock".parse().unwrap());
    }

    #[test]
    fn no_socket_and_no_runtime_dir_is_refused() {
        assert_eq!(with(&[]).daemon(None), Err(ConfigError::NoSocket));
    }

    #[test]
    fn a_default_socket_too_long_for_its_address_is_refused() {
        let dir = format!("/{}", "r".repeat(100));
        assert!(matches!(
            with(&[]).daemon(Some(dir.into())),
            Err(ConfigError::DefaultSocket(SocketPathError::TooLong { .. }))
        ));
    }

    fn data_dir(network: Network, data_dir: &str) -> DataDirArgs {
        DataDirArgs {
            network,
            data_dir: data_dir.parse().unwrap(),
        }
    }

    #[test]
    fn init_takes_the_network_and_the_data_dir_alone() {
        assert_eq!(
            command(&["init", "--network=signet", "--data-dir=/wallet"]),
            Command::Init(data_dir(Network::Signet, "/wallet"))
        );
    }

    #[test]
    fn restore_takes_the_network_and_the_data_dir_alone() {
        assert_eq!(
            command(&["restore", "--network=signet", "--data-dir=/wallet"]),
            Command::Restore(data_dir(Network::Signet, "/wallet"))
        );
    }

    #[test]
    fn show_seed_takes_the_network_and_the_data_dir_alone() {
        assert_eq!(
            command(&["show-seed", "--network=signet", "--data-dir=/wallet"]),
            Command::ShowSeed(data_dir(Network::Signet, "/wallet"))
        );
    }

    #[test]
    fn a_command_acts_on_its_networks_directory() {
        assert_eq!(
            data_dir(Network::Signet, "/wallet").dir(),
            "/wallet"
                .parse::<DataDir>()
                .unwrap()
                .network_dir(Network::Signet)
        );
    }

    #[test]
    fn a_command_without_a_network_is_refused() {
        for name in ["init", "restore", "show-seed"] {
            assert_eq!(
                tenderd(&[name, "--data-dir=/wallet"]).err().unwrap().kind(),
                ErrorKind::MissingRequiredArgument,
                "{name}"
            );
        }
    }

    #[test]
    fn a_daemon_flag_before_a_command_is_refused_rather_than_ignored() {
        let refused = tenderd(&["--data-dir=/elsewhere", "init", "--data-dir=/wallet"]);
        assert_eq!(refused.err().unwrap().kind(), ErrorKind::ArgumentConflict);
    }

    #[test]
    fn the_help_describes_the_daemon() {
        let help = tenderd(&["--help"]).err().unwrap().to_string();
        assert!(help.starts_with("The wallet's daemon"), "{help}");
    }

    #[test]
    fn init_without_a_data_dir_is_refused() {
        assert_eq!(
            tenderd(&["init"]).err().unwrap().kind(),
            ErrorKind::MissingRequiredArgument
        );
    }

    #[test]
    fn a_blank_data_dir_is_refused() {
        let refused = parsed(&[
            "--network=regtest",
            "--data-dir= ",
            "--esplora-url=http://127.0.0.1:3002",
            "--lsp-address=127.0.0.1:9735",
            &format!("--lsp-node-id={NODE_ID}"),
            "--rgs-url=http://127.0.0.1:8080",
        ]);
        assert_eq!(refused.err().unwrap().kind(), ErrorKind::ValueValidation);
    }

    #[test]
    fn the_rgs_url_is_required() {
        let args = required();
        let without: Vec<&str> = args
            .iter()
            .map(String::as_str)
            .filter(|arg| !arg.starts_with("--rgs-url="))
            .collect();
        assert_eq!(
            parsed(&without).err().unwrap().kind(),
            ErrorKind::MissingRequiredArgument
        );
    }

    #[test]
    fn onchain_fee_rate_splice_in_share_and_stuck_sends_default_and_refuse_invalid_overrides() {
        let defaults = with(&[]).daemon(Some("/run/user/1000".into())).unwrap();
        assert_eq!(
            defaults.settings.max_splice_in_fee_rate,
            MaxSpliceInFeeRate::default()
        );
        assert_eq!(
            defaults.settings.max_onchain_send_fee_rate,
            MaxOnchainSendFeeRate::default()
        );
        assert_eq!(
            defaults.settings.max_splice_in_fee_share,
            MaxSpliceInFeeShare::default()
        );
        assert_eq!(
            defaults.settings.max_sweep_fee_rate,
            MaxSweepFeeRate::default()
        );
        assert_eq!(
            defaults.settings.max_sweep_fee_share,
            MaxSweepFeeShare::default()
        );
        assert_eq!(
            defaults.settings.stuck_send_after,
            StuckSendAfter(Duration::from_secs(60))
        );

        for flag in [
            "--max-splice-in-fee-rate-sat-per-vb=0",
            "--max-splice-in-fee-rate-sat-per-vb=1.5",
            "--max-onchain-send-fee-rate-sat-per-vb=0",
            "--max-onchain-send-fee-rate-sat-per-vb=1.5",
            "--max-splice-in-fee-percent=0",
            "--max-splice-in-fee-percent=100",
            "--max-splice-in-fee-percent=30%",
            "--max-sweep-fee-rate-sat-per-vb=0",
            "--max-sweep-fee-rate-sat-per-vb=1.5",
            "--max-sweep-fee-percent=0",
            "--max-sweep-fee-percent=100",
            "--max-sweep-fee-percent=30%",
            "--stuck-send-after-secs=1.5",
        ] {
            let mut args = required();
            args.push(flag.to_string());
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            assert_eq!(
                parsed(&args).err().unwrap().kind(),
                ErrorKind::ValueValidation,
                "{flag}"
            );
        }
    }

    const LIMIT_VAR: &str = "TENDER_MAX_CLOSE_FEE_RATE_SAT_PER_VB";
    const ALLOW_VAR: &str = "TENDER_ALLOW_CLOSE_FEE_ABOVE_LIMIT";
    const SWEEP_RATE_VAR: &str = "TENDER_MAX_SWEEP_FEE_RATE_SAT_PER_VB";
    const SWEEP_SHARE_VAR: &str = "TENDER_MAX_SWEEP_FEE_PERCENT";
    const CHILD_FLAGS: &str = "TENDERD_TEST_FLAGS";
    const LIGHTNING_VAR: &str = "TENDER_LIGHTNING_SYNC_INTERVAL_SECS";

    fn close_fee_settings(flags: &[&str]) -> Result<(String, bool), ErrorKind> {
        let mut args = required();
        args.extend(flags.iter().map(ToString::to_string));
        args.push("--socket=/run/tenderd.sock".to_string());
        let config = parsed(&args.iter().map(String::as_str).collect::<Vec<_>>())
            .map_err(|error| error.kind())?;
        let settings = config.daemon(None).unwrap().settings;
        Ok((
            settings.max_close_fee_rate.to_string(),
            settings.allow_close_fee_above_limit,
        ))
    }

    #[test]
    #[ignore = "run by close_fee_settings_under in a process of its own"]
    fn print_close_fee_settings() {
        use std::io::Write;

        let flags = std::env::var(CHILD_FLAGS).unwrap_or_default();
        let flags: Vec<&str> = flags.split_whitespace().collect();
        let settings = close_fee_settings(&flags);
        writeln!(std::io::stdout(), "close fee: {settings:?}").unwrap();
    }

    fn close_fee_settings_under(vars: &[(&str, &str)], flags: &str) -> String {
        printed_under("print_close_fee_settings", "close fee: ", vars, flags)
    }

    /// What `printer` writes after `label` in a process with `vars` set, since setting a variable
    /// in this one needs `unsafe`.
    fn printed_under(printer: &str, label: &str, vars: &[(&str, &str)], flags: &str) -> String {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("config::tests::{printer}")])
            .args(["--ignored", "--nocapture"])
            .env_remove(LIMIT_VAR)
            .env_remove(ALLOW_VAR)
            .env_remove(SWEEP_RATE_VAR)
            .env_remove(SWEEP_SHARE_VAR)
            .env_remove(LIGHTNING_VAR)
            .envs(vars.iter().copied())
            .env(CHILD_FLAGS, flags)
            .output()
            .unwrap();
        let stdout = String::from_utf8(output.stdout).unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(
            output.status.success(),
            "child failed: stdout={stdout:?} stderr={stderr:?}"
        );
        let (_, shown) = stdout.split_once(label).expect(&stdout);
        shown.lines().next().unwrap().to_string()
    }

    #[test]
    fn close_fee_flags_default_to_25_sat_per_vb_and_the_exception_on() {
        assert_eq!(close_fee_settings(&[]), Ok(("25 sat/vB".to_string(), true)));
        assert_eq!(
            close_fee_settings(&[
                "--max-close-fee-rate-sat-per-vb=40",
                "--no-close-fee-above-limit"
            ]),
            Ok(("40 sat/vB".to_string(), false))
        );
        for flag in [
            "--max-close-fee-rate-sat-per-vb=0",
            "--max-close-fee-rate-sat-per-vb=1.5",
        ] {
            assert_eq!(
                close_fee_settings(&[flag]),
                Err(ErrorKind::ValueValidation),
                "{flag}"
            );
        }
        assert_eq!(
            close_fee_settings(&["--no-close-fee-above-limit=true"]),
            Err(ErrorKind::TooManyValues)
        );
    }

    #[test]
    fn close_fee_variables_set_the_limit_and_the_exception() {
        assert_eq!(
            close_fee_settings_under(&[(LIMIT_VAR, "40"), (ALLOW_VAR, "false")], ""),
            r#"Ok(("40 sat/vB", false))"#
        );
        assert_eq!(
            close_fee_settings_under(&[(ALLOW_VAR, "true")], ""),
            r#"Ok(("25 sat/vB", true))"#
        );
    }

    #[test]
    fn an_invalid_close_fee_variable_is_refused() {
        for (vars, kind) in [
            ((LIMIT_VAR, "0"), "ValueValidation"),
            ((LIMIT_VAR, "1.5"), "ValueValidation"),
            ((ALLOW_VAR, ""), "InvalidValue"),
            ((ALLOW_VAR, "0"), "InvalidValue"),
            ((ALLOW_VAR, "no"), "InvalidValue"),
        ] {
            assert_eq!(
                close_fee_settings_under(&[vars], ""),
                format!("Err({kind})"),
                "{vars:?}"
            );
        }
    }

    #[test]
    fn a_close_fee_flag_overrides_its_variable() {
        assert_eq!(
            close_fee_settings_under(
                &[(LIMIT_VAR, "40"), (ALLOW_VAR, "true")],
                "--max-close-fee-rate-sat-per-vb=50 --no-close-fee-above-limit",
            ),
            r#"Ok(("50 sat/vB", false))"#
        );
    }

    #[test]
    fn the_removed_onchain_fee_rate_flag_is_refused() {
        for value in ["4", ""] {
            let flag = format!("--max-onchain-fee-rate-sat-per-vb={value}");
            assert_eq!(
                with(&[&flag]).daemon(Some("/run/user/1000".into())),
                Err(ConfigError::RemovedOnchainFeeRateLimit),
                "{flag}"
            );
        }
    }

    #[test]
    fn the_removed_onchain_fee_rate_environment_variable_is_still_read() {
        let command = Config::augment_args(clap::Command::new("tenderd"));
        let removed = command
            .get_arguments()
            .find(|arg| arg.get_long() == Some("max-onchain-fee-rate-sat-per-vb"))
            .unwrap();
        assert_eq!(
            removed.get_env(),
            Some("TENDER_MAX_ONCHAIN_FEE_RATE_SAT_PER_VB".as_ref())
        );
    }

    fn sweep_fee_settings(flags: &[&str]) -> Result<(String, String), ErrorKind> {
        let mut args = required();
        args.extend(flags.iter().map(ToString::to_string));
        args.push("--socket=/run/tenderd.sock".to_string());
        let config = parsed(&args.iter().map(String::as_str).collect::<Vec<_>>())
            .map_err(|error| error.kind())?;
        let settings = config.daemon(None).unwrap().settings;
        Ok((
            settings.max_sweep_fee_rate.to_string(),
            settings.max_sweep_fee_share.to_string(),
        ))
    }

    #[test]
    #[ignore = "run by sweep_fee_settings_under in a process of its own"]
    fn print_sweep_fee_settings() {
        use std::io::Write;

        let flags = std::env::var(CHILD_FLAGS).unwrap_or_default();
        let flags: Vec<&str> = flags.split_whitespace().collect();
        let settings = sweep_fee_settings(&flags);
        writeln!(std::io::stdout(), "sweep fee: {settings:?}").unwrap();
    }

    fn sweep_fee_settings_under(vars: &[(&str, &str)], flags: &str) -> String {
        printed_under("print_sweep_fee_settings", "sweep fee: ", vars, flags)
    }

    #[test]
    fn sweep_fee_variables_set_and_validate_limits() {
        assert_eq!(
            sweep_fee_settings_under(&[], ""),
            r#"Ok(("25 sat/vB", "30%"))"#
        );
        assert_eq!(
            sweep_fee_settings_under(&[(SWEEP_RATE_VAR, "40"), (SWEEP_SHARE_VAR, "15")], ""),
            r#"Ok(("40 sat/vB", "15%"))"#
        );
        assert_eq!(
            sweep_fee_settings_under(
                &[(SWEEP_RATE_VAR, "40"), (SWEEP_SHARE_VAR, "15")],
                "--max-sweep-fee-rate-sat-per-vb=50 --max-sweep-fee-percent=20",
            ),
            r#"Ok(("50 sat/vB", "20%"))"#
        );
        for var in [
            (SWEEP_RATE_VAR, "0"),
            (SWEEP_RATE_VAR, "1.5"),
            (SWEEP_SHARE_VAR, "0"),
            (SWEEP_SHARE_VAR, "100"),
            (SWEEP_SHARE_VAR, "30%"),
        ] {
            assert_eq!(
                sweep_fee_settings_under(&[var], ""),
                "Err(ValueValidation)",
                "{var:?}"
            );
        }
    }
}
