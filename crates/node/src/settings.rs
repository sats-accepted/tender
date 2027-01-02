//! Spec 00, Boundaries & constraints: what the wallet connects to, parsed before the node is built.

use std::fmt;
use std::num::{NonZeroU64, ParseIntError};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use tender_core::activity::MaxActivityEntries;
use tender_core::closing::MaxSweepFeeShare;
use tender_core::fee_limit::{MaxLiquidityFee, MaxRoutingFee};
use tender_core::fee_rate::{
    MaxCloseFeeRate, MaxOnchainSendFeeRate, MaxSpliceInFeeRate, MaxSweepFeeRate,
};
use tender_core::network::Network;
use tender_core::outgoing::StuckSendAfter;
use tender_core::splice_in::MaxSpliceInFeeShare;
use tender_core::to_self_delay::ToSelfDelay;
use tender_ldk_engine::GraphSyncBounds;
use tender_ldk_engine::bitcoin::secp256k1::PublicKey;
use tender_ldk_engine::lightning::ln::msgs::SocketAddress;
use tender_ldk_engine::logger::LogLevel;

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum SettingsError {
    #[error("the data directory {dir:?} is blank")]
    BlankDataDir { dir: String },
    #[error("Esplora sync concurrency {requests} is outside LDK Node's {min}..={max} range")]
    EsploraSyncConcurrency { requests: u32, min: u32, max: u32 },
    #[error("the Esplora URL {url} is not http:// or https://, a host, an optional port and path")]
    EsploraUrl { url: String },
    #[error("parsing Lightning sync interval {value:?}")]
    LightningSyncInterval {
        value: String,
        #[source]
        source: ParseIntError,
    },
    #[error("the Lightning sync interval of {secs} s is below LDK Node's 10 s minimum")]
    LightningSyncIntervalTooShort { secs: u64 },
    #[error("the log file path {path:?} names no file")]
    LogFilePath { path: String },
    #[error("the Esplora non-history response cap of {bytes} B is below the {min} B floor")]
    MaxResponseBytesTooSmall { bytes: u32, min: u32 },
    #[error("parsing on-chain sync interval {value:?}")]
    OnchainSyncInterval {
        value: String,
        #[source]
        source: ParseIntError,
    },
    #[error("the on-chain sync interval of {secs} s is below LDK Node's 10 s minimum")]
    OnchainSyncIntervalTooShort { secs: u64 },
    #[error(
        "the Esplora page prevout budget of {page_bytes} B is below the per-transaction budget of {tx_bytes} B"
    )]
    PagePrevoutBudgetBelowTx { page_bytes: u32, tx_bytes: u32 },
    #[error(
        "the Esplora per-transaction prevout budget of {bytes} B is below the {min} B standard-transaction floor"
    )]
    PrevoutBudgetTooSmall { bytes: u32, min: u32 },
    #[error("the RGS URL {url} is not http:// or https://, a host, an optional port and path")]
    RgsUrl { url: String },
    #[error("the VSS URL {url} is not http:// or https://, a host, an optional port and path")]
    VssUrl { url: String },
}

/// The directory holding a directory per network; never blank.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DataDir(String);

impl FromStr for DataDir {
    type Err = SettingsError;

    fn from_str(dir: &str) -> Result<Self, Self::Err> {
        if dir.trim().is_empty() {
            Err(SettingsError::BlankDataDir {
                dir: dir.to_string(),
            })
        } else {
            Ok(Self(dir.to_string()))
        }
    }
}

impl fmt::Display for DataDir {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for DataDir {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl DataDir {
    /// The directory of `network`'s wallet in the data dir (spec 01, The data dir).
    pub fn network_dir(&self, network: Network) -> NetworkDir {
        NetworkDir {
            network,
            path: Path::new(&self.0).join(network.dir()),
        }
    }
}

/// One network's directory in the data dir, holding its wallet's mnemonic, records and node.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NetworkDir {
    network: Network,
    path: PathBuf,
}

impl fmt::Display for NetworkDir {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.path.display().fmt(f)
    }
}

impl AsRef<Path> for NetworkDir {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

impl NetworkDir {
    pub fn network(&self) -> Network {
        self.network
    }

    /// The path of the file `name` in the network's directory.
    pub(crate) fn file(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }

    /// The same network's directory at `path`, such as this one's canonical path.
    pub(crate) fn at(&self, path: PathBuf) -> Self {
        Self {
            network: self.network,
            path,
        }
    }
}

/// Whether `url` is `http://` or `https://`, a host, an optional port and an optional path, with
/// no credentials, query, fragment or trailing `/`: a base URL a client appends paths to.
fn is_base_url(url: &str) -> bool {
    url.strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
        .is_some_and(|rest| {
            let authority = rest.split('/').next().unwrap_or_default();
            let (host, port) = authority
                .split_once(':')
                .map_or((authority, None), |(host, port)| (host, Some(port)));
            !host.is_empty()
                && port.is_none_or(|port| port.parse::<u16>().is_ok_and(|port| port != 0))
                && !rest.ends_with('/')
                && !rest.contains(|c: char| "?#@".contains(c) || c.is_whitespace())
        })
}

/// An Esplora server's API: a base URL (see [`is_base_url`]) to which LDK Node's Esplora client
/// appends each endpoint's path.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EsploraUrl(String);

impl FromStr for EsploraUrl {
    type Err = SettingsError;

    fn from_str(url: &str) -> Result<Self, Self::Err> {
        if is_base_url(url) {
            Ok(Self(url.to_string()))
        } else {
            Err(SettingsError::EsploraUrl {
                url: url.to_string(),
            })
        }
    }
}

impl fmt::Display for EsploraUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A VSS server: a base URL (see [`is_base_url`]) to which the VSS client appends each route.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VssUrl(String);

impl VssUrl {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for VssUrl {
    type Err = SettingsError;

    fn from_str(url: &str) -> Result<Self, Self::Err> {
        if is_base_url(url) {
            Ok(Self(url.to_string()))
        } else {
            Err(SettingsError::VssUrl {
                url: url.to_string(),
            })
        }
    }
}

impl fmt::Display for VssUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A Rapid Gossip Sync server: a base URL (see [`is_base_url`]) to which LDK Node appends
/// `/<timestamp>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RgsUrl(String);

impl FromStr for RgsUrl {
    type Err = SettingsError;

    fn from_str(url: &str) -> Result<Self, Self::Err> {
        if is_base_url(url) {
            Ok(Self(url.to_string()))
        } else {
            Err(SettingsError::RgsUrl {
                url: url.to_string(),
            })
        }
    }
}

impl fmt::Display for RgsUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// How long one snapshot download may take, in seconds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RgsTimeout(pub NonZeroU64);

impl RgsTimeout {
    /// Engine `RGS_SYNC_TIMEOUT_SECS`, used when [`Settings::rgs_timeout`] is `None`.
    pub const DEFAULT_SECS: u64 = tender_ldk_engine::config::RGS_SYNC_TIMEOUT_SECS;
}

impl fmt::Display for RgsTimeout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} s", self.0)
    }
}

/// Bounds on Rapid Gossip Sync snapshots and the network graph they populate (spec 00, Routing).
/// `None` leaves each graph or entry limit unset and keeps the engine's built-in 15 MiB download
/// cap for `max_snapshot_bytes`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RgsLimits {
    pub max_channels: Option<u32>,
    pub max_nodes: Option<u32>,
    pub max_snapshot_bytes: Option<u32>,
    pub max_feature_bytes: Option<u16>,
    pub max_node_addresses: Option<u8>,
}

impl From<RgsLimits> for GraphSyncBounds {
    fn from(limits: RgsLimits) -> Self {
        Self {
            max_channels: limits.max_channels,
            max_nodes: limits.max_nodes,
            max_snapshot_bytes: limits.max_snapshot_bytes,
            max_feature_bytes: limits.max_feature_bytes,
            max_node_addresses: limits.max_node_addresses,
        }
    }
}

impl fmt::Display for RgsLimits {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let parts = [
            self.max_channels.map(|v| format!("max_channels {v}")),
            self.max_nodes.map(|v| format!("max_nodes {v}")),
            self.max_snapshot_bytes
                .map(|v| format!("max_snapshot_bytes {v} B")),
            self.max_feature_bytes
                .map(|v| format!("max_feature_bytes {v} B")),
            self.max_node_addresses
                .map(|v| format!("max_node_addresses {v}")),
        ];
        let mut shown = parts.into_iter().flatten();
        match shown.next() {
            None => f.write_str("defaults"),
            Some(first) => {
                f.write_str(&first)?;
                shown.try_for_each(|part| write!(f, ", {part}"))
            }
        }
    }
}

/// The room a new network graph reserves, in nodes and channels; a graph read back from LDK
/// Node's store is sized from its contents (spec 00, External evidence).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NetworkGraphCapacity {
    pub nodes: usize,
    pub channels: usize,
}

impl fmt::Display for NetworkGraphCapacity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} nodes and {} channels", self.nodes, self.channels)
    }
}

/// The LSP: the wallet's only peer, trusted at zero confirmations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Lsp {
    pub address: SocketAddress,
    pub node_id: PublicKey,
}

impl fmt::Display for Lsp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}@{}", self.node_id, self.address)
    }
}

/// Parallel requests the on-chain Esplora sync keeps in flight: 1..=64 (LDK Node's clamp bounds).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EsploraSyncConcurrency(u32);

impl EsploraSyncConcurrency {
    pub const MIN: u32 = 1;
    pub const MAX: u32 = 64;
    pub const DEFAULT: u32 = 4;

    /// # Errors
    ///
    /// Returns [`SettingsError::EsploraSyncConcurrency`] when `requests` is outside `1..=64`.
    pub const fn new(requests: u32) -> Result<Self, SettingsError> {
        if requests < Self::MIN || requests > Self::MAX {
            Err(SettingsError::EsploraSyncConcurrency {
                requests,
                min: Self::MIN,
                max: Self::MAX,
            })
        } else {
            Ok(Self(requests))
        }
    }

    pub const fn get(self) -> u32 {
        self.0
    }
}

impl Default for EsploraSyncConcurrency {
    fn default() -> Self {
        Self(Self::DEFAULT)
    }
}

impl fmt::Display for EsploraSyncConcurrency {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Prevout byte budget for one transaction on a history page: at least 640 KiB so no standard
/// transaction can stop the sync (spec 00, Boundaries & constraints and External evidence).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TxPrevoutBudget(u32);

impl TxPrevoutBudget {
    /// 640 KiB: above the weight-only standard-transaction prevout ceiling (spec 00, External
    /// evidence).
    pub const MIN_BYTES: u32 = 640 * 1024;
    pub const DEFAULT_BYTES: u32 = 4 * 1024 * 1024;

    /// # Errors
    ///
    /// Returns [`SettingsError::PrevoutBudgetTooSmall`] when `bytes` is below [`Self::MIN_BYTES`].
    pub const fn new(bytes: u32) -> Result<Self, SettingsError> {
        if bytes < Self::MIN_BYTES {
            Err(SettingsError::PrevoutBudgetTooSmall {
                bytes,
                min: Self::MIN_BYTES,
            })
        } else {
            Ok(Self(bytes))
        }
    }

    pub const fn bytes(self) -> u32 {
        self.0
    }
}

impl Default for TxPrevoutBudget {
    fn default() -> Self {
        Self(Self::DEFAULT_BYTES)
    }
}

impl fmt::Display for TxPrevoutBudget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} B", self.0)
    }
}

/// Bounds on the wallet's Esplora clients (spec 00, Boundaries & constraints).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EsploraLimits {
    sync_concurrency: EsploraSyncConcurrency,
    max_history_prevout_bytes: TxPrevoutBudget,
    max_history_page_prevout_bytes: u32,
    max_response_bytes: Option<u32>,
}

impl EsploraLimits {
    pub const DEFAULT_PAGE_PREVOUT_BYTES: u32 = 16 * 1024 * 1024;
    /// 64 KiB: above `GET /blocks` (~4-6 KiB) with headroom for extra fields (spec 00, Boundaries &
    /// constraints).
    pub const MIN_RESPONSE_BYTES: u32 = 64 * 1024;

    /// # Errors
    ///
    /// Returns [`SettingsError::PagePrevoutBudgetBelowTx`] when `max_history_page_prevout_bytes`
    /// is smaller than `max_history_prevout_bytes`.
    pub const fn new(
        sync_concurrency: EsploraSyncConcurrency,
        max_history_prevout_bytes: TxPrevoutBudget,
        max_history_page_prevout_bytes: u32,
    ) -> Result<Self, SettingsError> {
        if max_history_page_prevout_bytes < max_history_prevout_bytes.bytes() {
            Err(SettingsError::PagePrevoutBudgetBelowTx {
                page_bytes: max_history_page_prevout_bytes,
                tx_bytes: max_history_prevout_bytes.bytes(),
            })
        } else {
            Ok(Self {
                sync_concurrency,
                max_history_prevout_bytes,
                max_history_page_prevout_bytes,
                max_response_bytes: None,
            })
        }
    }

    /// Bounds non-history GET JSON, text and hex bodies read by both Esplora clients (spec 00,
    /// Boundaries & constraints); unset by default.
    ///
    /// # Errors
    ///
    /// Returns [`SettingsError::MaxResponseBytesTooSmall`] when `bytes` is below
    /// [`Self::MIN_RESPONSE_BYTES`].
    pub const fn with_max_response_bytes(self, bytes: u32) -> Result<Self, SettingsError> {
        if bytes < Self::MIN_RESPONSE_BYTES {
            Err(SettingsError::MaxResponseBytesTooSmall {
                bytes,
                min: Self::MIN_RESPONSE_BYTES,
            })
        } else {
            Ok(Self {
                max_response_bytes: Some(bytes),
                ..self
            })
        }
    }

    pub const fn sync_concurrency(&self) -> EsploraSyncConcurrency {
        self.sync_concurrency
    }

    pub const fn max_history_prevout_bytes(&self) -> TxPrevoutBudget {
        self.max_history_prevout_bytes
    }

    pub const fn max_history_page_prevout_bytes(&self) -> u32 {
        self.max_history_page_prevout_bytes
    }

    pub const fn max_response_bytes(&self) -> Option<u32> {
        self.max_response_bytes
    }
}

impl Default for EsploraLimits {
    /// 4 parallel requests, 4 MiB per transaction, 16 MiB per page, and no non-history response
    /// cap (spec 00, Boundaries & constraints).
    fn default() -> Self {
        Self {
            sync_concurrency: EsploraSyncConcurrency::default(),
            max_history_prevout_bytes: TxPrevoutBudget::default(),
            max_history_page_prevout_bytes: Self::DEFAULT_PAGE_PREVOUT_BYTES,
            max_response_bytes: None,
        }
    }
}

impl fmt::Display for EsploraLimits {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "concurrency {}, {} per tx, {} B per page",
            self.sync_concurrency,
            self.max_history_prevout_bytes,
            self.max_history_page_prevout_bytes
        )?;
        self.max_response_bytes
            .map_or(Ok(()), |bytes| write!(f, ", {bytes} B max response"))
    }
}

/// A file path for LDK Node's filesystem logger: non-blank and naming a file, not a root or dot.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LogFilePath(String);

impl FromStr for LogFilePath {
    type Err = SettingsError;

    fn from_str(path: &str) -> Result<Self, Self::Err> {
        // LDK Node's `Logger::new_fs_writer` skips opening a path with no parent and panics on log.
        if path.trim().is_empty() || Path::new(path).file_name().is_none() {
            Err(SettingsError::LogFilePath {
                path: path.to_string(),
            })
        } else {
            Ok(Self(path.to_string()))
        }
    }
}

impl fmt::Display for LogFilePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for LogFilePath {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

/// Where LDK Node writes its logs (spec 01, Start).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LogSink {
    /// Forward logs to the `log` crate facade.
    Facade,
    /// Write to a file: `<data_dir>/<network>/ldk_node.log` at `Debug` when fields are `None`.
    File {
        path: Option<LogFilePath>,
        max_level: Option<LogLevel>,
    },
}

impl Default for LogSink {
    /// LDK Node's default file writer in the data dir at `Debug` level.
    fn default() -> Self {
        Self::File {
            path: None,
            max_level: None,
        }
    }
}

impl fmt::Display for LogSink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Facade => f.write_str("log facade"),
            Self::File { path, max_level } => {
                match path {
                    None => f.write_str("default file")?,
                    Some(path) => write!(f, "file {path}")?,
                }
                max_level.map_or(Ok(()), |level| write!(f, " at {level:?}"))
            }
        }
    }
}

/// How often LDK Node's background loop syncs the Lightning wallet, in seconds: at least 10 s
/// (LDK Node's `WALLET_SYNC_INTERVAL_MINIMUM_SECS`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LightningSyncInterval(u64);

impl LightningSyncInterval {
    /// LDK Node's `WALLET_SYNC_INTERVAL_MINIMUM_SECS`, below which it clamps.
    pub const MIN_SECS: u64 = 10;

    /// # Errors
    ///
    /// Returns [`SettingsError::LightningSyncIntervalTooShort`] when `secs` is below
    /// [`Self::MIN_SECS`].
    pub const fn new(secs: u64) -> Result<Self, SettingsError> {
        if secs < Self::MIN_SECS {
            Err(SettingsError::LightningSyncIntervalTooShort { secs })
        } else {
            Ok(Self(secs))
        }
    }

    pub const fn secs(self) -> u64 {
        self.0
    }
}

impl FromStr for LightningSyncInterval {
    type Err = SettingsError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let secs = value
            .parse::<u64>()
            .map_err(|source| SettingsError::LightningSyncInterval {
                value: value.to_string(),
                source,
            })?;
        Self::new(secs)
    }
}

impl fmt::Display for LightningSyncInterval {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} s", self.0)
    }
}

/// How often LDK Node's background loop syncs the on-chain wallet, in seconds: at least 10 s
/// (LDK Node's `WALLET_SYNC_INTERVAL_MINIMUM_SECS`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OnchainSyncInterval(u64);

impl OnchainSyncInterval {
    /// LDK Node's `WALLET_SYNC_INTERVAL_MINIMUM_SECS`, below which it clamps.
    pub const MIN_SECS: u64 = 10;

    /// # Errors
    ///
    /// Returns [`SettingsError::OnchainSyncIntervalTooShort`] when `secs` is below [`Self::MIN_SECS`].
    pub const fn new(secs: u64) -> Result<Self, SettingsError> {
        if secs < Self::MIN_SECS {
            Err(SettingsError::OnchainSyncIntervalTooShort { secs })
        } else {
            Ok(Self(secs))
        }
    }

    pub const fn secs(self) -> u64 {
        self.0
    }
}

impl FromStr for OnchainSyncInterval {
    type Err = SettingsError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let secs = value
            .parse::<u64>()
            .map_err(|source| SettingsError::OnchainSyncInterval {
                value: value.to_string(),
                source,
            })?;
        Self::new(secs)
    }
}

impl fmt::Display for OnchainSyncInterval {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} s", self.0)
    }
}

/// The network the wallet runs on, what it connects to, the most a receive pays the LSP, and any
/// routing-fee limit overriding the default for a send that names none.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Settings {
    pub network: Network,
    pub esplora_url: EsploraUrl,
    pub esplora_limits: EsploraLimits,
    /// LDK Node's 30 s when `None` (spec 01, Start).
    pub lightning_sync_interval: Option<LightningSyncInterval>,
    /// LDK Node's 80 s when `None` (spec 01, Start).
    pub onchain_sync_interval: Option<OnchainSyncInterval>,
    pub log: LogSink,
    pub lsp: Lsp,
    pub rgs_url: RgsUrl,
    /// LDK Node's 5 s when `None`.
    pub rgs_timeout: Option<RgsTimeout>,
    /// Runtime bounds on RGS snapshots and the network graph they populate; each field defaults to
    /// `None` (spec 00, Routing).
    pub rgs_limits: RgsLimits,
    /// LDK's default when `None`: room for mainnet's public network there, none elsewhere (spec
    /// 00, External evidence).
    pub network_graph_capacity: Option<NetworkGraphCapacity>,
    /// Whether to read the network graph from storage at startup and persist it during periodic
    /// pruning and on shutdown (defaults to `true` in daemon callers; spec 00, Routing).
    pub persist_network_graph: bool,
    pub our_to_self_delay: ToSelfDelay,
    pub max_liquidity_fee: MaxLiquidityFee,
    pub max_routing_fee: Option<MaxRoutingFee>,
    pub max_splice_in_fee_rate: MaxSpliceInFeeRate,
    pub max_onchain_send_fee_rate: MaxOnchainSendFeeRate,
    pub max_splice_in_fee_share: MaxSpliceInFeeShare,
    pub max_sweep_fee_rate: MaxSweepFeeRate,
    pub max_sweep_fee_share: MaxSweepFeeShare,
    pub max_close_fee_rate: MaxCloseFeeRate,
    /// Whether a force-close and its preimage claims may pay over `max_close_fee_rate`
    /// (defaults to `true`; spec 00, Fee limits).
    pub allow_close_fee_above_limit: bool,
    pub max_activity_entries: MaxActivityEntries,
    pub stuck_send_after: StuckSendAfter,
}

impl fmt::Display for Settings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}, Esplora {}, LSP {}, RGS {}",
            self.network, self.esplora_url, self.lsp, self.rgs_url
        )?;
        self.rgs_timeout
            .map_or(Ok(()), |timeout| write!(f, " within {timeout}"))?;
        if self.rgs_limits != RgsLimits::default() {
            write!(f, ", RGS limits ({})", self.rgs_limits)?;
        }
        if self.esplora_limits != EsploraLimits::default() {
            write!(f, ", Esplora limits ({})", self.esplora_limits)?;
        }
        self.lightning_sync_interval.map_or(Ok(()), |interval| {
            write!(f, ", Lightning sync every {interval}")
        })?;
        self.onchain_sync_interval.map_or(Ok(()), |interval| {
            write!(f, ", on-chain sync every {interval}")
        })?;
        if self.log != LogSink::default() {
            write!(f, ", logs to {}", self.log)?;
        }
        self.network_graph_capacity
            .map_or(Ok(()), |room| write!(f, ", graph room for {room}"))?;
        if !self.persist_network_graph {
            f.write_str(", network graph in memory only")?;
        }
        if self.our_to_self_delay != ToSelfDelay::default() {
            write!(f, ", to_self_delay {}", self.our_to_self_delay)?;
        }
        write!(f, ", at most {}", self.max_liquidity_fee)?;
        self.max_routing_fee
            .map_or(Ok(()), |fee| write!(f, " and {fee} by default"))?;
        if self.max_splice_in_fee_rate != MaxSpliceInFeeRate::default() {
            write!(
                f,
                ", max splice-in fee rate {}",
                self.max_splice_in_fee_rate
            )?;
        }
        if self.max_onchain_send_fee_rate != MaxOnchainSendFeeRate::default() {
            write!(
                f,
                ", max on-chain send fee rate {}",
                self.max_onchain_send_fee_rate
            )?;
        }
        if self.max_splice_in_fee_share != MaxSpliceInFeeShare::default() {
            write!(
                f,
                ", max splice-in fee share {}",
                self.max_splice_in_fee_share
            )?;
        }
        if self.max_sweep_fee_rate != MaxSweepFeeRate::default() {
            write!(f, ", max sweep fee rate {}", self.max_sweep_fee_rate)?;
        }
        if self.max_sweep_fee_share != MaxSweepFeeShare::default() {
            write!(f, ", max sweep fee share {}", self.max_sweep_fee_share)?;
        }
        if self.max_close_fee_rate != MaxCloseFeeRate::default() {
            write!(f, ", max close fee rate {}", self.max_close_fee_rate)?;
        }
        if !self.allow_close_fee_above_limit {
            f.write_str(", no close fee above the limit")?;
        }
        if self.max_activity_entries != MaxActivityEntries::default() {
            write!(f, ", max activity entries {}", self.max_activity_entries)?;
        }
        if self.stuck_send_after != StuckSendAfter::default() {
            write!(
                f,
                ", sends stuck after {} s",
                self.stuck_send_after.0.as_secs()
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn a_blank_data_dir_is_refused() {
        for dir in ["", " "] {
            let refused = Err(SettingsError::BlankDataDir {
                dir: dir.to_string(),
            });
            assert_eq!(dir.parse::<DataDir>(), refused);
        }
    }

    #[test]
    fn each_networks_directory_is_named_for_it_in_the_data_dir() {
        let data_dir: DataDir = "/wallet".parse().unwrap();
        for (network, dir) in [
            (Network::Regtest, "/wallet/regtest"),
            (Network::Signet, "/wallet/signet"),
        ] {
            let network_dir = data_dir.network_dir(network);
            assert_eq!(network_dir.as_ref(), Path::new(dir));
            assert_eq!(network_dir.to_string(), dir);
            assert_eq!(network_dir.network(), network);
        }
    }

    #[test]
    fn esplora_urls_are_http_or_https_with_a_host_and_no_credentials_query_or_trailing_slash() {
        for url in [
            "http://127.0.0.1:3002",
            "https://mempool.space/signet/api",
            "https://esplora.example:8443",
        ] {
            assert!(url.parse::<EsploraUrl>().is_ok(), "{url}");
        }
        let refused = [
            "127.0.0.1:3002",
            "tcp://host:1",
            "https://host/api/",
            "https://user@host",
            "https://host?x=1",
            "https://host:0",
        ];
        for url in refused {
            let error = Err(SettingsError::EsploraUrl {
                url: url.to_string(),
            });
            assert_eq!(url.parse::<EsploraUrl>(), error);
        }
    }

    #[test]
    fn rgs_urls_are_http_or_https_with_a_host_and_no_credentials_query_or_trailing_slash() {
        for url in [
            "http://127.0.0.1:8080",
            "https://rapidsync.lightningdevkit.org/snapshot/v2",
            "https://rgs.example:8443/v2",
        ] {
            assert!(url.parse::<RgsUrl>().is_ok(), "{url}");
        }
        let refused = [
            "127.0.0.1:8080",
            "tcp://host:1",
            "http://",
            "http:///snapshot",
            "https://host/",
            "https://host/snapshot/",
            "https://host?since=0",
            "https://host#v2",
            "https://ho st",
            "http://:8080",
            "http://host:port",
            "http://host:0",
            "https://user:key@host",
        ];
        for url in refused {
            let error = Err(SettingsError::RgsUrl {
                url: url.to_string(),
            });
            assert_eq!(url.parse::<RgsUrl>(), error);
        }
    }

    #[test]
    fn a_vss_url_that_is_not_a_base_url_is_refused_by_name() {
        assert!("https://vss.example/vss".parse::<VssUrl>().is_ok());
        for url in ["", "vss.example", "https://vss.example/", "https://u@host"] {
            let error = Err(SettingsError::VssUrl {
                url: url.to_string(),
            });
            assert_eq!(url.parse::<VssUrl>(), error);
        }
    }

    #[test]
    fn esplora_limits_default_to_the_wallets_bounds() {
        let limits = EsploraLimits::default();
        assert_eq!(limits.sync_concurrency().get(), 4);
        assert_eq!(limits.max_history_prevout_bytes().bytes(), 4 * 1024 * 1024);
        assert_eq!(limits.max_history_page_prevout_bytes(), 16 * 1024 * 1024);
        assert_eq!(limits.max_response_bytes(), None);
    }

    #[test]
    fn esplora_limits_can_cap_non_history_responses_above_the_floor() {
        for bad in [0, 2048, EsploraLimits::MIN_RESPONSE_BYTES - 1] {
            assert_eq!(
                EsploraLimits::default().with_max_response_bytes(bad),
                Err(SettingsError::MaxResponseBytesTooSmall {
                    bytes: bad,
                    min: EsploraLimits::MIN_RESPONSE_BYTES,
                })
            );
        }
        let at_floor = EsploraLimits::default()
            .with_max_response_bytes(EsploraLimits::MIN_RESPONSE_BYTES)
            .unwrap();
        assert_eq!(at_floor.max_response_bytes(), Some(65_536));

        let limits = EsploraLimits::default()
            .with_max_response_bytes(1_048_576)
            .unwrap();
        assert_eq!(limits.max_response_bytes(), Some(1_048_576));
        assert!(
            limits.to_string().ends_with(", 1048576 B max response"),
            "{limits}"
        );
    }

    #[test]
    fn esplora_limits_enforce_concurrency_and_prevout_floors() {
        for bad in [0, 65, u32::MAX] {
            assert_eq!(
                EsploraSyncConcurrency::new(bad),
                Err(SettingsError::EsploraSyncConcurrency {
                    requests: bad,
                    min: 1,
                    max: 64,
                })
            );
        }
        assert_eq!(EsploraSyncConcurrency::new(1).unwrap().get(), 1);
        assert_eq!(EsploraSyncConcurrency::new(64).unwrap().get(), 64);

        for bad in [0, 551_279, TxPrevoutBudget::MIN_BYTES - 1] {
            assert_eq!(
                TxPrevoutBudget::new(bad),
                Err(SettingsError::PrevoutBudgetTooSmall {
                    bytes: bad,
                    min: TxPrevoutBudget::MIN_BYTES,
                })
            );
        }
        let floor = TxPrevoutBudget::new(TxPrevoutBudget::MIN_BYTES).unwrap();
        assert_eq!(floor.bytes(), 655_360);

        let one = EsploraSyncConcurrency::new(1).unwrap();
        assert_eq!(
            EsploraLimits::new(one, floor, floor.bytes() - 1),
            Err(SettingsError::PagePrevoutBudgetBelowTx {
                page_bytes: floor.bytes() - 1,
                tx_bytes: floor.bytes(),
            })
        );
        let tight = EsploraLimits::new(one, floor, floor.bytes()).unwrap();
        assert_eq!(tight.max_history_page_prevout_bytes(), floor.bytes());
    }

    fn base_display_settings() -> Settings {
        Settings {
            network: Network::Regtest,
            esplora_url: "http://127.0.0.1:3002".parse().unwrap(),
            esplora_limits: EsploraLimits::new(
                EsploraSyncConcurrency::new(1).unwrap(),
                TxPrevoutBudget::new(1_048_576).unwrap(),
                4_194_304,
            )
            .unwrap(),
            lightning_sync_interval: None,
            onchain_sync_interval: None,
            log: LogSink::default(),
            lsp: Lsp {
                address: "127.0.0.1:9735".parse().unwrap(),
                node_id: "02eec7245d6b7d2ccb30380bfbe2a3648cd7a942653f5aa340edcea1f283686619"
                    .parse()
                    .unwrap(),
            },
            rgs_url: "http://127.0.0.1:8080".parse().unwrap(),
            rgs_timeout: Some(RgsTimeout(NonZeroU64::new(120).unwrap())),
            rgs_limits: RgsLimits::default(),
            network_graph_capacity: None,
            persist_network_graph: true,
            our_to_self_delay: ToSelfDelay::default(),
            max_liquidity_fee: MaxLiquidityFee::default(),
            max_routing_fee: None,
            max_splice_in_fee_rate: MaxSpliceInFeeRate::default(),
            max_onchain_send_fee_rate: MaxOnchainSendFeeRate::default(),
            max_splice_in_fee_share: MaxSpliceInFeeShare::default(),
            max_sweep_fee_rate: MaxSweepFeeRate::default(),
            max_sweep_fee_share: MaxSweepFeeShare::default(),
            max_close_fee_rate: MaxCloseFeeRate::default(),
            allow_close_fee_above_limit: true,
            max_activity_entries: MaxActivityEntries::default(),
            stuck_send_after: StuckSendAfter::default(),
        }
    }

    #[test]
    fn settings_display_keeps_rgs_timeout_with_rgs_when_esplora_limits_are_set() {
        let settings = base_display_settings();
        let shown = settings.to_string();
        assert!(
            shown.contains(
                "RGS http://127.0.0.1:8080 within 120 s, Esplora limits (concurrency 1, 1048576 B per tx, 4194304 B per page)"
            ),
            "{shown}"
        );
        for omitted in [
            "RGS limits",
            "network graph in memory only",
            "logs to",
            "Lightning sync",
            "on-chain sync",
            "to_self_delay",
            "max splice-in fee rate",
            "max on-chain send fee rate",
            "max splice-in fee share",
            "max sweep fee rate",
            "max sweep fee share",
            "close fee",
            "max activity entries",
            "sends stuck",
        ] {
            assert!(!shown.contains(omitted), "{shown}");
        }
        let with_facade = Settings {
            rgs_limits: RgsLimits {
                max_channels: Some(28_671),
                max_nodes: Some(7_167),
                max_snapshot_bytes: Some(2_097_152),
                max_feature_bytes: Some(256),
                max_node_addresses: Some(4),
            },
            persist_network_graph: false,
            lightning_sync_interval: Some(LightningSyncInterval::new(11).unwrap()),
            onchain_sync_interval: Some(OnchainSyncInterval::new(10).unwrap()),
            log: LogSink::Facade,
            our_to_self_delay: ToSelfDelay::new(288).unwrap(),
            max_splice_in_fee_rate: "10".parse().unwrap(),
            max_onchain_send_fee_rate: "8".parse().unwrap(),
            max_splice_in_fee_share: "20".parse().unwrap(),
            max_sweep_fee_rate: "30".parse().unwrap(),
            max_sweep_fee_share: "15".parse().unwrap(),
            max_close_fee_rate: "40".parse().unwrap(),
            allow_close_fee_above_limit: false,
            max_activity_entries: MaxActivityEntries::new(500).unwrap(),
            stuck_send_after: StuckSendAfter(Duration::from_secs(90)),
            ..settings
        };
        assert!(
            with_facade.to_string().contains(
                ", RGS limits (max_channels 28671, max_nodes 7167, max_snapshot_bytes 2097152 B, \
                 max_feature_bytes 256 B, max_node_addresses 4), Esplora limits"
            ),
            "{with_facade}"
        );
        assert!(
            with_facade.to_string().contains(
                ", Lightning sync every 11 s, on-chain sync every 10 s, logs to log facade, \
                 network graph in memory only, to_self_delay 288 blocks, at most"
            ),
            "{with_facade}"
        );
        assert!(
            with_facade.to_string().ends_with(
                ", max splice-in fee rate 10 sat/vB, max on-chain send fee rate 8 sat/vB, max \
                 splice-in fee share 20%, max sweep fee rate 30 sat/vB, max sweep fee share 15%, \
                 max close fee rate 40 sat/vB, no close fee above the \
                 limit, max activity entries 500 entries, sends stuck \
                 after 90 s"
            ),
            "{with_facade}"
        );
    }

    #[test]
    fn lightning_sync_interval_requires_at_least_ldk_nodes_minimum() {
        for secs in [10, 30, 600] {
            let interval = LightningSyncInterval::new(secs).unwrap();
            assert_eq!(interval.secs(), secs);
            assert_eq!(
                secs.to_string().parse::<LightningSyncInterval>(),
                Ok(interval)
            );
            assert_eq!(interval.to_string(), format!("{secs} s"));
        }
        for secs in [0, 1, 9] {
            let expected = Err(SettingsError::LightningSyncIntervalTooShort { secs });
            assert_eq!(LightningSyncInterval::new(secs), expected);
            assert_eq!(secs.to_string().parse::<LightningSyncInterval>(), expected);
        }
        for bad in ["", "abc", "-10", "10s", "18446744073709551616"] {
            assert_eq!(
                bad.parse::<LightningSyncInterval>(),
                Err(SettingsError::LightningSyncInterval {
                    value: bad.to_string(),
                    source: bad.parse::<u64>().unwrap_err(),
                })
            );
        }
    }

    #[test]
    fn onchain_sync_interval_requires_at_least_ldk_nodes_minimum() {
        for secs in [10, 80, 600] {
            let interval = OnchainSyncInterval::new(secs).unwrap();
            assert_eq!(interval.secs(), secs);
            assert_eq!(
                secs.to_string().parse::<OnchainSyncInterval>(),
                Ok(interval)
            );
            assert_eq!(interval.to_string(), format!("{secs} s"));
        }
        for secs in [0, 1, 9] {
            let expected = Err(SettingsError::OnchainSyncIntervalTooShort { secs });
            assert_eq!(OnchainSyncInterval::new(secs), expected);
            assert_eq!(secs.to_string().parse::<OnchainSyncInterval>(), expected);
        }
        for bad in ["", "abc", "-10", "10s", "18446744073709551616"] {
            assert_eq!(
                bad.parse::<OnchainSyncInterval>(),
                Err(SettingsError::OnchainSyncInterval {
                    value: bad.to_string(),
                    source: bad.parse::<u64>().unwrap_err(),
                })
            );
        }
    }

    #[test]
    fn log_sink_defaults_to_ldk_nodes_file_writer() {
        assert_eq!(
            LogSink::default(),
            LogSink::File {
                path: None,
                max_level: None,
            }
        );
    }

    #[test]
    fn a_log_file_path_must_name_a_file() {
        for valid in ["node.log", "/var/log/tender/ldk.log"] {
            assert_eq!(valid.parse::<LogFilePath>().unwrap().as_ref(), valid);
        }
        for refused in ["", " ", "/", ".", ".."] {
            assert_eq!(
                refused.parse::<LogFilePath>(),
                Err(SettingsError::LogFilePath {
                    path: refused.to_string(),
                })
            );
        }
    }

    #[test]
    fn log_sink_display_names_the_facade_or_file_and_level() {
        assert_eq!(LogSink::Facade.to_string(), "log facade");
        assert_eq!(
            LogSink::File {
                path: Some("/var/log/node.log".parse().unwrap()),
                max_level: Some(LogLevel::Info),
            }
            .to_string(),
            "file /var/log/node.log at Info"
        );
        assert_eq!(
            LogSink::File {
                path: None,
                max_level: Some(LogLevel::Warn),
            }
            .to_string(),
            "default file at Warn"
        );
    }

    #[test]
    fn rgs_limits_default_displays_defaults_and_converts_into_graph_sync_bounds() {
        let default = RgsLimits::default();
        assert_eq!(default.to_string(), "defaults");
        assert_eq!(GraphSyncBounds::from(default), GraphSyncBounds::default());

        let custom = RgsLimits {
            max_channels: Some(1_000),
            max_nodes: Some(500),
            max_snapshot_bytes: Some(1_048_576),
            max_feature_bytes: Some(128),
            max_node_addresses: Some(4),
        };
        assert_eq!(
            custom.to_string(),
            "max_channels 1000, max_nodes 500, max_snapshot_bytes 1048576 B, max_feature_bytes 128 B, max_node_addresses 4"
        );
        assert_eq!(
            GraphSyncBounds::from(custom),
            GraphSyncBounds {
                max_channels: Some(1_000),
                max_nodes: Some(500),
                max_snapshot_bytes: Some(1_048_576),
                max_feature_bytes: Some(128),
                max_node_addresses: Some(4),
            }
        );

        let partial = RgsLimits {
            max_nodes: Some(250),
            max_node_addresses: Some(2),
            ..RgsLimits::default()
        };
        assert_eq!(partial.to_string(), "max_nodes 250, max_node_addresses 2");
    }
}
