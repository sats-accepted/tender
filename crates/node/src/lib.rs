//! Spec 00: the node shell. Builds and runs LDK Node as the LSP's client; the
//! configuration is pure and tested, the rest only calls LDK Node.

mod activity;
mod activity_store;
mod address;
mod balance;
#[cfg(test)]
mod bench;
mod channels;
mod detached;
#[cfg(any(test, feature = "fault-injection"))]
pub mod faults;
mod follow;
mod hand_off;
mod invoices;
mod kv;
mod kv_migration;
mod lnurl;
mod lock;
mod locks;
mod mnemonic;
mod onchain_sends;
mod pay;
mod receive;
mod recover;
mod settings;
mod slot;
mod splice_in;
mod splice_out;
mod status;
mod store_mode;
#[cfg(test)]
mod temp_data_dir;
#[cfg(feature = "storage-vss")]
mod vss;
#[cfg(test)]
#[cfg(feature = "storage-vss")]
mod vss_tests;
mod wait;

use std::collections::HashMap;
use std::panic::resume_unwind;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub use activity_store::{
    ActivityDecodeError, ActivityEntryError, ActivityPageEntry, ActivityPageError,
    ActivityPageNext, ActivityStoreError, ActivityTagField, CorruptMetaError, CorruptRowError,
};
use activity_store::{ActivityStore, IndexScanTask};
pub use address::AddressError;
pub use balance::{BalanceError, BalanceReport, WalletSyncTimes};
pub use channels::{
    Channel, ChannelState, ChannelsError, CloseAccepted, CloseError, CloseMode, Commitments,
    Funding,
};
use detached::{DETACHED_STOP_WAIT, DetachedTasks};
pub use follow::{
    BumpEnd, FollowBumpError, FollowError, FollowOnchainError, InvoiceEnd, OnchainSendEnd, SendEnd,
};
use hand_off::HandOffs;
pub use invoices::{
    InvalidCursorCause, Invoice, InvoiceEntry, InvoiceEntryError, InvoiceError, InvoicePage,
    InvoiceState, InvoicesError, PageNext, RecordError, RepairError,
};
pub use kv::{
    KvBatchKey, KvBatchOpKind, KvError, KvOperation, NamedRateTooLow, RecordDecodeError,
    WipeEvidence,
};
use kv::{KvStore, SharedStore};
pub use lnurl::{LnurlError, LnurlSendError, LnurlTransportError, NameHint, PreparedLightningSend};
pub use lock::LockError;
pub use locks::{HeldCoin, LockReport, LockReportError, LostLockRecord};
pub use mnemonic::{
    EntropyError, Mnemonic, PhraseError, ReadMnemonicError, VssStoreId, VssStoreIdError,
    WriteMnemonicError,
};
pub use onchain_sends::{
    NotOnchainSendFailure, OnchainPayment, OnchainSendFailure, OnchainSendId, OnchainSendState,
    OnchainSendTag, SettleError,
};
pub use pay::{
    Attempt, Bolt11SendAllError, NotReason, ParseInvoiceError, PayError, Payment, PreflightDetail,
    PreflightFit, PreflightHeadroom, Reason, RoutingFeeError, RoutingFeeEstimate, SendPreflight,
    SendState,
};
pub use receive::{Receivable, ReceiveError};
pub use recover::{
    ChainRequestError, PreviewedRecoverySweep, RecordAccess, RecoverError, RecoveredSweep,
    StaticRemoteRecoveryReport,
};
pub use settings::{
    DataDir, EsploraLimits, EsploraSyncConcurrency, EsploraUrl, LightningSyncInterval, LogFilePath,
    LogSink, Lsp, NetworkDir, NetworkGraphCapacity, OnchainSyncInterval, RgsLimits, RgsTimeout,
    RgsUrl, Settings, SettingsError, TxPrevoutBudget, VssUrl,
};
use slot::SpliceSlot;
use splice_in::{SpliceInConfig, SpliceInEvent, SpliceInStoreError};
pub use splice_in::{SpliceInError, SpliceInFailure};
pub use splice_out::{
    BumpOnchainError, BumpOnchainReason, DuplicateSend, OnchainPreflight, OnchainSendError,
    OnchainSendReason, OnchainSendSource, OnchainTierPreflight, OnchainTierQuote, TierQuoteOutcome,
};
pub use status::{GraphSize, StatusError, SyncTimes, WalletStatus};
pub use store_mode::{StoreBackend, StoreModeError, StoreModeParseError, StoreModeState};
pub use tender_core as core;
pub use tender_core::activity::{
    ActivityArithmeticError, ActivityEntry, ActivityId, ActivityIdError, ActivityKind,
    ActivityPage, ActivityStatus, ArithmeticOp, CheckpointSummary, CloseActivityStatus,
    ClosingType, FINALIZATION_DEPTH, LnSendActivityStatus, MAX_UNATTRIBUTED_ENTRIES,
    MaxActivityEntries, MaxActivityEntriesTooLow, NotSendFailure, OnchainActivityStatus,
    OnchainSendActivityStatus, PRUNE_BATCH, Priced, SendFailure, SignedMsat,
    SpliceInActivityStatus, UnattributedId, UserSpliceId,
};
pub use tender_core::amount::{Msat, NotMsat, Ppm, Sat};
pub use tender_core::balance::{Balance, CloseFundingNeeded, PendingPart, SignedSplice};
pub use tender_core::closing::{ClosingHold, MaxSweepFeeShare, Unlocks};
pub use tender_core::cursor::{ActivityCursor, CursorError, InvoiceCursor};
pub use tender_core::error::ErrorKind;
pub use tender_core::fee_limit::{MaxLiquidityFee, MaxRoutingFee};
pub use tender_core::fee_rate::{
    FeePriority, FeeRate, MaxCloseFeeRate, MaxOnchainSendFeeRate, MaxSpliceInFeeRate,
    MaxSweepFeeRate, NotFeePriority, NotSatPerKvb, NotSatPerVb, OnchainFeeEstimates, ResolvedRate,
    SatPerKvb, SatPerKvbTooLow, SatPerVb, SatPerVbZero,
};
pub use tender_core::invoice::{DEFAULT_EXPIRY_SECS, Paid, address_qr, receive_qr};
pub use tender_core::lnurl::{
    CallbackUrl, LightningAddress, LnurlParamsError, LnurlPayParams, LnurlPayUrl, LnurlTarget,
    LnurlTargetError, LnurlVerifyError, OutsideSendable, UrlError, parse_lnurl_target,
};
pub use tender_core::network::{Network, NotNetwork};
pub use tender_core::onchain_send::{
    Amount as OnchainAmount, BumpCheck, Cost, ExactAmount, FeeSelection, LeftOut, NamedRate,
    NotExactAmount, RateRefused, Refused as OnchainRefused, SignedSend, SignedState, Version,
    bump_baseline_txid, check_confirming_bump, estimated_replacement_fee,
};
pub use tender_core::outgoing::StuckSendAfter;
pub use tender_core::quote::{PaymentSizes, Refusal as QuoteRefusal};
pub use tender_core::receive::UnlockedSplice;
use tender_core::report;
pub use tender_core::scan::{
    BarkAddress, CashuRequest, Destination, Found, InvoiceCurrency, Malformed, Method,
    OnchainPayee, ParserContract, Payable, RetrySet, ScanError, destination,
    payable_from_destination,
};
pub use tender_core::send::{SendAllError, SendAllPlan};
pub use tender_core::splice_in::{FeeShareOutOfRange, HeldPart, MaxSpliceInFeeShare, NotFeeShare};
pub use tender_core::to_self_delay::{ToSelfDelay, ToSelfDelayTooLow};
pub use tender_ldk_engine::bitcoin::secp256k1::PublicKey;
use tender_ldk_engine::config::{
    AnchorChannelsConfig, BackgroundSyncConfig, Config, EsploraResponseLimits, EsploraSyncConfig,
    EsploraTxSource, ZeroFeeCommitmentsPolicy,
};
pub use tender_ldk_engine::entropy::NodeEntropy;
#[cfg(feature = "storage-vss")]
use tender_ldk_engine::io::vss_store::VssStore;
#[cfg(feature = "storage-vss")]
pub use tender_ldk_engine::io::vss_store::{
    FreshnessCell, FreshnessCellError, FreshnessCellState, FreshnessHandoffState, FreshnessMark,
    FreshnessMismatch, FreshnessStartMode, KeyMismatch, LeasePolicy, PersistentDeviceId,
    StoreIdentity, VssLeaseLost, VssStartMode, VssStoreBuildError,
};
pub use tender_ldk_engine::io::{BatchKVStore, BatchKVStoreSync, BatchOp, MAX_BATCH_OPS};
pub use tender_ldk_engine::lightning::ln::channelmanager::PaymentId;
pub use tender_ldk_engine::lightning::ln::msgs::{
    DecodeError, SocketAddress, SocketAddressParseError,
};
pub use tender_ldk_engine::lightning::ln::types::ChannelId;
pub use tender_ldk_engine::lightning::util::persist::PaginatedKVStore;
pub use tender_ldk_engine::lightning_invoice::{
    Bolt11Invoice, CreationError, Currency, ParseOrSemanticError,
};
pub use tender_ldk_engine::lightning_types::payment::PaymentHash;
pub use tender_ldk_engine::logger::LogLevel;
pub use tender_ldk_engine::{
    BuildError, ChainQuery, CloseChannelError, FailStop, FailStopCause, FailStopOperation,
    FailStopRecord, FailStopWaitOutcome, GraphSyncBoundError, NodeError, RgsSyncStatus, bip39,
    bitcoin, io,
};
use tender_ldk_engine::{
    Builder, ChannelDetails, CloseBumpConfig, Node, SweepConfig, SweepFeePercent,
};
use tokio::runtime::{Handle, RuntimeFlavor};
use tokio::task::{JoinError, JoinHandle};
#[cfg(feature = "storage-vss")]
pub use vss::VssConfig;
pub use wait::{
    DepositConfirmation, EventsEnded, FailedBack, Next, NotFailedBack, Refusal, Subscription,
    Unhandled, WalletEvent,
};
use wait::{
    EventChannels, Events, NodeEventSink, PHASE2_STOP_WAIT, Phase2Shutdown, Phase2TxSlot,
    PostEventWork, StartupState,
};

#[derive(Debug, thiserror::Error)]
pub enum StartError {
    #[error("building the node ({settings})")]
    Build {
        settings: Box<Settings>,
        #[source]
        source: BuildError,
    },
    #[error("making the data dir {data_dir} the user's alone")]
    DataDirMode {
        data_dir: NetworkDir,
        #[source]
        source: std::io::Error,
    },
    #[error(
        "starting with a host store requires an explicit log sink (LogSink::Facade or \
         LogSink::File with a path)"
    )]
    DefaultLogSinkWithStore,
    /// The `fault-injection` feature's plan cannot be read.
    #[cfg(feature = "fault-injection")]
    #[error("reading the store's fault plan")]
    Faults(#[source] faults::PlanError),
    #[error(transparent)]
    Kv(KvError),
    #[error("legacy filesystem store at {path} exists without {sqlite_path}; move {path} aside")]
    LegacyStore { path: String, sqlite_path: String },
    #[error(transparent)]
    Lock(LockError),
    #[error("reading the mnemonic")]
    Mnemonic(#[source] ReadMnemonicError),
    #[error("checking LDK Node's store at {path}")]
    NodeStoreCheck {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("making LDK Node's store {path} readable by its owner only")]
    NodeStoreMode {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("opening LDK Node's store at {path}")]
    OpenNodeStore {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[cfg(feature = "storage-vss")]
    #[error("opening the VSS store at {url}")]
    OpenVssStore {
        url: VssUrl,
        #[source]
        source: Box<VssStoreBuildError>,
    },
    #[error(transparent)]
    Repair(RepairError),
    #[error("the runtime is {flavor:?}; LDK Node needs a multi-threaded one")]
    Runtime { flavor: RuntimeFlavor },
    #[error("starting the node ({settings}): the runtime shut down")]
    Shutdown {
        settings: Box<Settings>,
        #[source]
        source: JoinError,
    },
    #[error("SQLite store at {path} has {pragma} = {effective}, expected {requested}")]
    SqliteDurability {
        effective: String,
        path: String,
        pragma: &'static str,
        requested: String,
    },
    #[error("starting the node ({settings})")]
    Start {
        settings: Box<Settings>,
        #[source]
        source: NodeError,
    },
    #[error(transparent)]
    StoreMode(StoreModeError),
    #[cfg(feature = "storage-vss")]
    #[error(transparent)]
    VssStoreId(VssStoreIdError),
}

/// Why [`Wallet::stop`] failed. An event loop that ended on an error left the event it was on
/// unhandled, to replay at the next start.
#[derive(Debug, thiserror::Error)]
pub enum StopError {
    /// The node stopped, but writes of calls already made were still running when the wait for
    /// them ran out. They go on for as long as the runtime runs.
    #[error(
        "the node stopped, but {remaining} of the wallet's write tasks still ran after {waited:?}{}",
        loop_ended_on(unhandled.as_deref())
    )]
    DetachedTasksTimedOut {
        remaining: usize,
        /// The error the event loop ended on, `None` if it stopped as told.
        unhandled: Option<Arc<Unhandled>>,
        waited: Duration,
    },
    /// The node stopped cleanly, but the event loop had ended on an error.
    #[error("the event loop ended on an error")]
    Events(#[source] Arc<Unhandled>),
    #[error("stopping the node{}", loop_ended_on(unhandled.as_deref()))]
    Node {
        /// Whether the node's own background tasks all joined cleanly (for fail-stop, whether the
        /// fail-stop task completed with every node task joined). Separate from runtime safety for
        /// unrelated host tasks, and fail-stop never releases a VSS lease.
        quiescent: bool,
        #[source]
        source: NodeError,
        /// The error the event loop ended on, `None` if it stopped as told.
        unhandled: Option<Arc<Unhandled>>,
    },
    /// The node stopped and detached writes drained, but at least one of the node's background
    /// tasks panicked or outlasted its shutdown timeout.
    #[error(
        "the node stopped, but its background tasks did not all finish cleanly{}",
        loop_ended_on(unhandled.as_deref())
    )]
    NotQuiescent {
        /// The error the event loop ended on, `None` if it stopped as told.
        unhandled: Option<Arc<Unhandled>>,
    },
    #[error("stopping the node: the runtime shut down{}", loop_ended_on(unhandled.as_deref()))]
    Shutdown {
        #[source]
        source: JoinError,
        /// The error the event loop ended on, `None` if it stopped as told; a loop the shutdown
        /// cut off reads as [`Unhandled::LoopDropped`], even if it was failing on another error.
        unhandled: Option<Arc<Unhandled>>,
    },
}

/// `unhandled` with its causes, for a message whose own source is another error.
fn loop_ended_on(unhandled: Option<&Unhandled>) -> String {
    unhandled.map_or_else(String::new, |unhandled| {
        format!(
            " (the wallet's event loop had ended on: {})",
            report::causes(unhandled)
        )
    })
}

impl StopError {
    /// Whether the node's background tasks are known to have all ended cleanly without timing out
    /// or panicking.
    ///
    /// On a fail-stop (`StopError::Node { source: NodeError::NotRunning, .. }`), `true` means the
    /// fail-stop task finished with every node task joined so dropping the runtime will not race
    /// its timers. It does not cover unrelated tasks spawned by the host, and fail-stop never
    /// releases a VSS lease.
    pub fn is_quiescent(&self) -> bool {
        match self {
            Self::DetachedTasksTimedOut { .. }
            | Self::NotQuiescent { .. }
            | Self::Shutdown { .. } => false,
            Self::Events(_) => true,
            Self::Node { quiescent, .. } => *quiescent,
        }
    }

    /// What a stop came to, from [`Wallet::shut_down`] and the error the event loop ended on.
    fn of(
        stopped: Result<StopOutcome, JoinError>,
        unhandled: Option<Arc<Unhandled>>,
    ) -> Result<(), Self> {
        match (stopped, unhandled) {
            (Err(source), unhandled) => Err(Self::Shutdown { source, unhandled }),
            (Ok(StopOutcome::NodeFailed { quiescent, source }), unhandled) => Err(Self::Node {
                quiescent,
                source,
                unhandled,
            }),
            (Ok(StopOutcome::DetachedTimedOut { remaining }), unhandled) => {
                Err(Self::DetachedTasksTimedOut {
                    remaining,
                    unhandled,
                    waited: DETACHED_STOP_WAIT,
                })
            }
            (Ok(StopOutcome::Drained { quiescent: false }), unhandled) => {
                Err(Self::NotQuiescent { unhandled })
            }
            (Ok(StopOutcome::Drained { quiescent: true }), None) => Ok(()),
            (Ok(StopOutcome::Drained { quiescent: true }), Some(unhandled)) => {
                Err(Self::Events(unhandled))
            }
        }
    }
}

/// Outcome of stopping the node and draining detached wallet write tasks.
enum StopOutcome {
    DetachedTimedOut { remaining: usize },
    Drained { quiescent: bool },
    NodeFailed { quiescent: bool, source: NodeError },
}

/// The network as LDK Node and `bitcoin` name it, such as for a `VssStoreBuilder`.
pub fn ldk_network(network: Network) -> bitcoin::Network {
    match network {
        Network::Regtest => bitcoin::Network::Regtest,
        Network::Signet => bitcoin::Network::Signet,
    }
}

/// LDK Node's configuration for the wallet.
fn config(settings: &Settings, storage_dir_path: Option<&NetworkDir>) -> Config {
    let lsp = vec![settings.lsp.node_id];
    Config {
        // LDK Node f6de704 reads `storage_dir_path` in `build_with_store` only inside
        // `setup_logger` when the file logger has no path (`src/builder.rs:2859-2879`).
        storage_dir_path: storage_dir_path.map_or_else(String::new, ToString::to_string),
        network: ldk_network(settings.network),
        listening_addresses: None,
        trusted_peers_0conf: lsp.clone(),
        // Spec 00, Channel type: any other inbound channel is refused before it is accepted.
        inbound_channel_peer_allowlist: Some(lsp),
        zero_fee_commitments_policy: ZeroFeeCommitmentsPolicy::RequiredForInbound,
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
        our_to_self_delay: Some(settings.our_to_self_delay.blocks()),
        anchor_channels_config: AnchorChannelsConfig {
            // Spec 00, Channel type: LDK Node never broadcasts the wallet's own close of a channel
            // with a peer listed here, whatever coins the wallet has.
            trusted_peers_no_reserve: Vec::new(),
            per_channel_reserve_sats: 0,
            enable_zero_fee_commitments: true,
        },
        ..Config::default()
    }
}

/// Spec 00, Fee limits: the limit on what the wallet's force-close and its claims pay.
fn close_bump_config(settings: &Settings) -> CloseBumpConfig {
    let limit = FeeRate::from(settings.max_close_fee_rate).sat_per_kwu();
    CloseBumpConfig {
        max_fee_rate_sat_per_kwu: Some(u32::try_from(limit).unwrap_or(u32::MAX)),
        allow_above_limit_for_claimed_htlcs: settings.allow_close_fee_above_limit,
    }
}

/// Spec 03, Fee rate: the fee limits on LDK's automatic closed-channel output sweeper.
fn sweep_config(settings: &Settings) -> SweepConfig {
    let limit = FeeRate::from(settings.max_sweep_fee_rate).sat_per_kwu();
    #[expect(
        clippy::expect_used,
        reason = "MaxSweepFeeShare and SweepFeePercent both validate 1..=99"
    )]
    let max_fee_percent = Some(
        SweepFeePercent::new(settings.max_sweep_fee_share.percent())
            .expect("MaxSweepFeeShare is validated in 1..=99"),
    );
    SweepConfig {
        max_fee_rate_sat_per_kwu: Some(u32::try_from(limit).unwrap_or(u32::MAX)),
        max_fee_percent,
    }
}

/// Spec 00, Boundaries & constraints: what the wallet reads from the Esplora server is bounded
/// wherever the bound gives a payer no way to stop the sync.
fn esplora_sync_config(
    limits: EsploraLimits,
    lightning_sync_interval: Option<LightningSyncInterval>,
    onchain_sync_interval: Option<OnchainSyncInterval>,
) -> EsploraSyncConfig {
    const MIB: u32 = 1024 * 1024;
    let default = EsploraSyncConfig::default();
    let background_sync_config =
        default
            .background_sync_config
            .map(|background| BackgroundSyncConfig {
                lightning_wallet_sync_interval_secs: lightning_sync_interval.map_or(
                    background.lightning_wallet_sync_interval_secs,
                    LightningSyncInterval::secs,
                ),
                onchain_wallet_sync_interval_secs: onchain_sync_interval.map_or(
                    background.onchain_wallet_sync_interval_secs,
                    OnchainSyncInterval::secs,
                ),
                ..background
            });
    EsploraSyncConfig {
        background_sync_config,
        onchain_wallet_tx_source: EsploraTxSource::Raw,
        onchain_wallet_sync_concurrency: limits.sync_concurrency().get(),
        response_limits: EsploraResponseLimits {
            max_redirects: Some(0),
            max_raw_response_size: Some(4 * MIB),
            max_response_size: limits.max_response_bytes(),
            max_error_message_len: Some(512),
            max_history_prevout_bytes: Some(limits.max_history_prevout_bytes().bytes()),
            max_history_page_prevout_bytes: Some(limits.max_history_page_prevout_bytes()),
        },
        ..default
    }
}

/// Whether the backing store is trusted against rollback for holder force-closes.
/// Local SQLite is trusted (not cryptographically proven; a restored stale backup can still lose
/// the channel balance on force-close); host-supplied stores are unproven.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StoreFreshness {
    HostStoreUnproven,
    #[cfg(feature = "storage-sqlite")]
    LocalSqlite,
    /// A VSS store this session created, or matched against a `FreshnessCell` (spec 06).
    #[cfg(feature = "storage-vss")]
    VssFreshnessProven,
}

impl StoreFreshness {
    pub(crate) const fn allows_force_close(self) -> bool {
        match self {
            Self::HostStoreUnproven => false,
            #[cfg(feature = "storage-sqlite")]
            Self::LocalSqlite => true,
            #[cfg(feature = "storage-vss")]
            Self::VssFreshnessProven => true,
        }
    }
}

/// What holds a started wallet's state.
enum Backing {
    Host,
    #[cfg(feature = "storage-sqlite")]
    LocalSqlite,
    #[cfg(feature = "storage-vss")]
    Vss(VssStore),
}

impl Backing {
    fn freshness(&self) -> StoreFreshness {
        match self {
            Self::Host => StoreFreshness::HostStoreUnproven,
            #[cfg(feature = "storage-sqlite")]
            Self::LocalSqlite => StoreFreshness::LocalSqlite,
            #[cfg(feature = "storage-vss")]
            Self::Vss(store) if store.is_freshness_proven() => StoreFreshness::VssFreshnessProven,
            #[cfg(feature = "storage-vss")]
            Self::Vss(_) => StoreFreshness::HostStoreUnproven,
        }
    }
}

/// A running node. Its methods run LDK Node's blocking calls on the runtime it started on, so
/// they may be awaited from any runtime. `stop` it before that runtime shuts down: a drop only
/// begins the shutdown.
pub struct Wallet {
    activity: ActivityStore,
    network: Network,
    kv: KvStore,
    lsp: PublicKey,
    our_to_self_delay: ToSelfDelay,
    max_liquidity_fee: MaxLiquidityFee,
    max_routing_fee: Option<MaxRoutingFee>,
    max_splice_in_fee_rate: MaxSpliceInFeeRate,
    max_onchain_send_fee_rate: MaxOnchainSendFeeRate,
    max_splice_in_fee_share: MaxSpliceInFeeShare,
    hand_offs: HandOffs,
    rgs_url: RgsUrl,
    runtime: Handle,
    node: Arc<Node>,
    events: Events,
    index_scan: IndexScanTask,
    splice_slot: SpliceSlot,
    detached: DetachedTasks,
    store_freshness: StoreFreshness,
    /// The store whose lease a stop releases.
    #[cfg(feature = "storage-vss")]
    vss: Option<VssStore>,
}

/// How long a started node may take to reestablish its channel with the LSP.
const RECONNECT: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(100);

/// Whether the wallet has channels with the LSP, and a usable one.
pub(crate) enum Channels {
    None,
    Unusable { waited: Duration },
    Usable { waited: bool },
}

#[cfg(feature = "storage-sqlite")]
fn check_no_legacy_fs_store(dir: &NetworkDir) -> Result<(), StartError> {
    let fs_store = dir.file("fs_store");
    let sqlite_path = dir.file(tender_ldk_engine::io::sqlite_store::SQLITE_DB_FILE_NAME);
    let check = |path: &std::path::Path| {
        path.try_exists()
            .map_err(|source| StartError::NodeStoreCheck {
                path: path.display().to_string(),
                source,
            })
    };
    if check(&fs_store)? && !check(&sqlite_path)? {
        return Err(StartError::LegacyStore {
            path: fs_store.display().to_string(),
            sqlite_path: sqlite_path.display().to_string(),
        });
    }
    Ok(())
}

#[cfg(feature = "storage-sqlite")]
fn prepare_sqlite_dir(dir: &NetworkDir) -> Result<StoreModeState, StartError> {
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;

    std::fs::set_permissions(dir.as_ref(), Permissions::from_mode(0o700)).map_err(|source| {
        StartError::DataDirMode {
            data_dir: dir.clone(),
            source,
        }
    })?;
    let sqlite_path = dir.file(tender_ldk_engine::io::sqlite_store::SQLITE_DB_FILE_NAME);
    match store_mode::read(dir).map_err(StartError::StoreMode)? {
        None => {
            check_no_legacy_fs_store(dir)?;
            store_mode::write(
                dir,
                &store_mode::StoreMode {
                    backend: StoreBackend::Sqlite,
                    state: StoreModeState::Initializing,
                },
            )
            .map_err(StartError::StoreMode)?;
            Ok(StoreModeState::Initializing)
        }
        Some(mode) if mode.backend != StoreBackend::Sqlite => {
            Err(StartError::StoreMode(StoreModeError::BackendMismatch {
                path: dir.file(store_mode::FILE).display().to_string(),
                configured: StoreBackend::Sqlite,
                recorded: mode.backend,
            }))
        }
        Some(mode) if mode.state == StoreModeState::Ready => {
            let exists = sqlite_path
                .try_exists()
                .map_err(|source| StartError::NodeStoreCheck {
                    path: sqlite_path.display().to_string(),
                    source,
                })?;
            if !exists {
                return Err(StartError::StoreMode(StoreModeError::StoreMissing {
                    path: dir.file(store_mode::FILE).display().to_string(),
                    store_path: sqlite_path.display().to_string(),
                }));
            }
            Ok(StoreModeState::Ready)
        }
        Some(_) => {
            check_no_legacy_fs_store(dir)?;
            Ok(StoreModeState::Initializing)
        }
    }
}

#[cfg(feature = "storage-sqlite")]
fn promote_sqlite_ready(dir: &NetworkDir, state: StoreModeState) -> Result<(), StartError> {
    if state == StoreModeState::Initializing {
        store_mode::write(
            dir,
            &store_mode::StoreMode {
                backend: StoreBackend::Sqlite,
                state: StoreModeState::Ready,
            },
        )
        .map_err(StartError::StoreMode)?;
    }
    Ok(())
}

#[cfg(feature = "storage-sqlite")]
fn owners(path: &std::path::Path, create: bool) -> std::io::Result<()> {
    use std::fs::{self, OpenOptions, Permissions};
    use std::io::ErrorKind as IoErrorKind;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    if create {
        OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)?;
    }
    match fs::set_permissions(path, Permissions::from_mode(0o600)) {
        Err(error) if !create && error.kind() == IoErrorKind::NotFound => Ok(()),
        set => set,
    }
}

/// Creates `file` in `data_dir` if absent and sets mode 0600 on it and its SQLite sidecars.
#[cfg(feature = "storage-sqlite")]
pub(crate) fn restrict_sqlite_files(
    data_dir: &NetworkDir,
    file: &str,
) -> Result<(), (std::path::PathBuf, std::io::Error)> {
    [(data_dir.file(file), true)]
        .into_iter()
        .chain(
            ["-wal", "-shm", "-journal"].map(|end| (data_dir.file(&format!("{file}{end}")), false)),
        )
        .try_for_each(|(path, create)| owners(&path, create).map_err(|source| (path, source)))
}

#[cfg(feature = "storage-sqlite")]
fn restrict_node_sqlite(dir: &NetworkDir) -> Result<(), StartError> {
    let file = tender_ldk_engine::io::sqlite_store::SQLITE_DB_FILE_NAME;
    restrict_sqlite_files(dir, file).map_err(|(path, source)| StartError::NodeStoreMode {
        path: path.display().to_string(),
        source,
    })
}

#[cfg(feature = "storage-sqlite")]
fn synchronous_level_name(code: i64) -> &'static str {
    match code {
        0 => "OFF",
        1 => "NORMAL",
        2 => "FULL",
        3 => "EXTRA",
        _ => "UNKNOWN",
    }
}

#[cfg(feature = "storage-sqlite")]
fn map_sqlite_open_error(
    path: String,
    source: tender_ldk_engine::lightning::io::Error,
) -> StartError {
    use tender_ldk_engine::io::sqlite_store::DurabilityModeError;

    if let Some(mismatch) = source
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<DurabilityModeError>())
    {
        match mismatch {
            DurabilityModeError::JournalModeMismatch {
                requested,
                effective,
            } => StartError::SqliteDurability {
                path,
                pragma: "journal_mode",
                requested: (*requested).to_string(),
                effective: effective.clone(),
            },
            DurabilityModeError::SynchronousMismatch {
                requested,
                requested_code,
                effective_code,
            } => StartError::SqliteDurability {
                path,
                pragma: "synchronous",
                requested: format!("{requested} ({requested_code})"),
                effective: format!(
                    "{} ({effective_code})",
                    synchronous_level_name(*effective_code)
                ),
            },
        }
    } else {
        StartError::OpenNodeStore {
            path,
            source: source.into(),
        }
    }
}

#[cfg(feature = "storage-sqlite")]
fn open_sqlite_store(
    dir: &NetworkDir,
) -> Result<tender_ldk_engine::io::sqlite_store::SqliteStore, StartError> {
    use tender_ldk_engine::io::sqlite_store::{KV_TABLE_NAME, SQLITE_DB_FILE_NAME, SqliteStore};

    let path = dir.file(SQLITE_DB_FILE_NAME).display().to_string();
    SqliteStore::new(
        dir.as_ref().to_path_buf(),
        Some(SQLITE_DB_FILE_NAME.to_string()),
        Some(KV_TABLE_NAME.to_string()),
    )
    .map_err(|source| map_sqlite_open_error(path, source))
}

struct StartedInner {
    activity: ActivityStore,
    backing: Option<Backing>,
    channels: EventChannels,
    initial_deadlines: Vec<(PaymentHash, Duration)>,
    initial_deposits: HashMap<bitcoin::Txid, DepositConfirmation>,
    initial_splice_events: Vec<SpliceInEvent>,
    kv: KvStore,
    node: Arc<Node>,
    phase2_tx_slot: Phase2TxSlot,
    queued_onchain_send_events:
        tokio::sync::mpsc::UnboundedReceiver<onchain_sends::OnchainSendEvent>,
    wallet_started_at_secs: u64,
}

struct Started {
    inner: Option<StartedInner>,
    runtime: Handle,
}

impl Drop for Started {
    fn drop(&mut self) {
        let Some(inner) = self.inner.take() else {
            return;
        };
        let StartedInner {
            backing,
            node,
            phase2_tx_slot,
            ..
        } = inner;
        // Never drop `Arc<Node>` inline on a cancelled launch while engine tasks may hold upgraded
        // `Weak<Node>` clones: stop the node asynchronously first so engine callbacks exit cleanly.
        self.runtime.spawn(async move {
            wait::close_phase2_slot(&phase2_tx_slot);
            let stop_res = node.stop_async().await;
            if node.fail_stop().is_some() {
                let _ = node.wait_fail_stop_done().await;
                #[cfg(feature = "storage-vss")]
                if let Some(Backing::Vss(_)) = backing {
                    log::warn!("the VSS lease stays held: the node fail-stopped");
                }
            } else {
                #[cfg(feature = "storage-vss")]
                if let Some(Backing::Vss(store)) = backing {
                    let release_ok =
                        matches!(stop_res, Ok(true)) && node.quiescent_for_lease_release();
                    vss::release(&store, release_ok).await;
                }
                #[cfg(not(feature = "storage-vss"))]
                let _ = (stop_res, backing);
            }
            drop(node);
        });
    }
}

#[cfg_attr(
    not(feature = "storage-vss"),
    expect(
        dead_code,
        reason = "only start_with_vss inspects lease release eligibility"
    )
)]
#[derive(Debug)]
enum StartFailureQuiescence {
    FailStopped,
    Quiescent(bool),
}

/// Initializes `tender`, builds LDK Node, runs exclusive startup repair, and starts the node.
///
/// A failure carries whether a remote store's lease may be released: nothing the start spawned
/// can still write.
#[expect(
    clippy::too_many_arguments,
    reason = "each start passes its own store and store-mode hook"
)]
fn build_and_start<S: PaginatedKVStore + BatchKVStore + Send + Sync + 'static>(
    settings: &Settings,
    storage_dir_path: Option<&NetworkDir>,
    mnemonic: &Mnemonic,
    runtime: &Handle,
    kv_store: S,
    store_mode_ready: bool,
    after_schema: impl FnOnce() -> Result<(), StartError>,
    fail_stop: impl Fn(&FailStop) + Send + Sync + 'static,
) -> Result<Started, (Box<StartError>, StartFailureQuiescence)> {
    let (node, kv) = build_node(
        settings,
        storage_dir_path,
        mnemonic,
        runtime,
        kv_store,
        store_mode_ready,
        after_schema,
        fail_stop,
    )
    .map_err(|error| (Box::new(error), StartFailureQuiescence::Quiescent(true)))?;
    let node = Arc::new(node);
    match repair_and_start(settings, runtime, &node, &kv) {
        Ok(repaired) => {
            let phase2_tx_slot = Arc::clone(&repaired.channels.phase2_tx_slot);
            Ok(Started {
                inner: Some(StartedInner {
                    activity: repaired.activity,
                    backing: None,
                    channels: repaired.channels,
                    initial_deadlines: repaired.initial_deadlines,
                    initial_deposits: repaired.initial_deposits,
                    initial_splice_events: repaired.initial_splice_events,
                    kv,
                    node,
                    phase2_tx_slot,
                    queued_onchain_send_events: repaired.queued_onchain_send_events,
                    wallet_started_at_secs: repaired.wallet_started_at_secs,
                }),
                runtime: runtime.clone(),
            })
        }
        Err((error, phase2_tx_slot)) => {
            if let Some(slot) = phase2_tx_slot {
                wait::close_phase2_slot(&slot);
            }
            if node.fail_stop().is_some() {
                let _ = runtime.block_on(node.wait_fail_stop_done());
                Err((error, StartFailureQuiescence::FailStopped))
            } else {
                Err((
                    error,
                    StartFailureQuiescence::Quiescent(node.quiescent_for_lease_release()),
                ))
            }
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "the arguments of `build_and_start`"
)]
fn build_node<S: PaginatedKVStore + BatchKVStore + Send + Sync + 'static>(
    settings: &Settings,
    storage_dir_path: Option<&NetworkDir>,
    mnemonic: &Mnemonic,
    runtime: &Handle,
    kv_store: S,
    store_mode_ready: bool,
    after_schema: impl FnOnce() -> Result<(), StartError>,
    fail_stop: impl Fn(&FailStop) + Send + Sync + 'static,
) -> Result<(Node, KvStore), StartError> {
    let (shared, kv) = SharedStore::pair(kv_store);
    runtime
        .block_on(kv::init_schema(&kv, settings.network, store_mode_ready))
        .map_err(StartError::Kv)?;
    after_schema()?;
    let refused = |source| StartError::Build {
        settings: Box::new(settings.clone()),
        source,
    };
    let mut builder = Builder::from_config(config(settings, storage_dir_path));
    builder.set_runtime(runtime.clone()).map_err(refused)?;
    builder.set_fail_stop_handler(fail_stop);
    builder.set_close_bump_config(close_bump_config(settings));
    builder.set_sweep_config(sweep_config(settings));
    match &settings.log {
        LogSink::Facade => {
            builder.set_log_facade_logger();
        }
        LogSink::File { path, max_level } => {
            builder.set_filesystem_logger(path.as_ref().map(ToString::to_string), *max_level);
        }
    }
    builder
        .set_chain_source_esplora(
            settings.esplora_url.to_string(),
            Some(esplora_sync_config(
                settings.esplora_limits,
                settings.lightning_sync_interval,
                settings.onchain_sync_interval,
            )),
        )
        // Zero-conf trust comes from `Config::trusted_peers_0conf`.
        .add_liquidity_source(
            settings.lsp.node_id,
            settings.lsp.address.clone(),
            None,
            false,
        );
    builder.set_persist_network_graph(settings.persist_network_graph);
    let rgs_url = settings.rgs_url.to_string();
    let rgs_timeout = settings
        .rgs_timeout
        .map_or(RgsTimeout::DEFAULT_SECS, |timeout| timeout.0.get());
    builder.set_gossip_source_rgs_with_config(rgs_url, rgs_timeout, settings.rgs_limits.into());
    if let Some(room) = settings.network_graph_capacity {
        builder.set_network_graph_capacity(room.nodes, room.channels);
    }
    let node = builder
        .build_with_store(mnemonic.entropy(), shared)
        .map_err(refused)?;
    #[cfg(test)]
    if let Some(hook) = BEFORE_REPLAY.lock().ok().and_then(|mut slot| slot.take()) {
        hook(&node);
    }
    Ok((node, kv))
}

struct Repaired {
    activity: ActivityStore,
    channels: EventChannels,
    initial_deadlines: Vec<(PaymentHash, Duration)>,
    initial_deposits: HashMap<bitcoin::Txid, DepositConfirmation>,
    initial_splice_events: Vec<SpliceInEvent>,
    queued_onchain_send_events:
        tokio::sync::mpsc::UnboundedReceiver<onchain_sends::OnchainSendEvent>,
    wallet_started_at_secs: u64,
}

#[expect(
    clippy::too_many_lines,
    reason = "runs the full exclusive pre-start repair sequence, installs the EventSink, and starts the node"
)]
fn repair_and_start(
    settings: &Settings,
    runtime: &Handle,
    node: &Arc<Node>,
    kv: &KvStore,
) -> Result<Repaired, (Box<StartError>, Option<Phase2TxSlot>)> {
    // Exclusive startup repair runs before Node::start and before Wallet is returned (spec 04).
    let activity = ActivityStore::new(kv.clone());
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|source| {
            (
                Box::new(StartError::Repair(RepairError::Clock(source))),
                None,
            )
        })?;
    match runtime.block_on(activity.resume_pending_delete(now.as_secs())) {
        Ok(_) => {}
        Err(ActivityStoreError::CorruptMeta(source)) => {
            log::warn!(
                "passing over corrupt activity checkpoint metadata during startup: {source}"
            );
        }
        Err(source) => {
            return Err((
                Box::new(StartError::Repair(RepairError::Activity(source))),
                None,
            ));
        }
    }
    wait::drain_legacy_events(node, kv, &activity, runtime)
        .map_err(|err| (Box::new(StartError::Repair(err)), None))?;
    let channels = node.list_channels();
    let initial_splice_events = runtime
        .block_on(splice_in::reconcile_orphaned_negotiating(
            kv, &activity, node, &channels,
        ))
        .map_err(|err| {
            (
                Box::new(StartError::Repair(match err {
                    SpliceInStoreError::Activity { source, .. } => RepairError::Activity(*source),
                    SpliceInStoreError::Kv(source) => RepairError::Kv(source),
                })),
                None,
            )
        })?;
    runtime
        .block_on(onchain_sends::repair(
            kv,
            &activity,
            |id, query| onchain_sends::send_view_on_node(node, id, query),
            |id, op_id| onchain_sends::broadcast_prepared_on_node(node, id, op_id),
        ))
        .map_err(|source| {
            (
                Box::new(StartError::Repair(match source {
                    SettleError::Activity { source, .. } => RepairError::Activity(*source),
                    SettleError::Kv(source) => RepairError::Kv(source),
                    source => RepairError::OnchainSend(source),
                })),
                None,
            )
        })?;
    let initial_deadlines = runtime
        .block_on(invoices::repair_open_invoices(node, kv, now))
        .map_err(|err| (Box::new(StartError::Repair(err)), None))?;
    // Seeded before `Node::start` so first-sync deposits still raise `onchain_received`.
    let initial_deposits = wait::seed_seen_deposits(&node.onchain_payment().list_unspent());
    let status = node.status();
    let wallet_started_at_secs = now
        .as_secs()
        .max(status.latest_lightning_wallet_sync_timestamp.unwrap_or(0))
        .max(status.latest_onchain_wallet_sync_timestamp.unwrap_or(0));

    let event_channels = EventChannels::new();
    let phase2_tx_slot = Arc::clone(&event_channels.phase2_tx_slot);
    let queued_onchain_send_events = kv.onchain_sends.attach_events();
    let sink = NodeEventSink::new(
        Arc::downgrade(node),
        kv.clone(),
        activity.clone(),
        settings.lsp.node_id,
        Arc::clone(&phase2_tx_slot),
        Arc::clone(&event_channels.subscriber_tx_slot),
        Arc::clone(&event_channels.end),
        Arc::clone(&event_channels.splice_watch_pending),
    );
    node.set_event_sink(sink).map_err(|source| {
        (
            Box::new(StartError::Start {
                settings: Box::new(settings.clone()),
                source,
            }),
            Some(Arc::clone(&phase2_tx_slot)),
        )
    })?;
    node.start().map_err(|source| {
        (
            Box::new(StartError::Start {
                settings: Box::new(settings.clone()),
                source,
            }),
            Some(phase2_tx_slot),
        )
    })?;
    #[cfg(test)]
    if let Some(hook) = AFTER_START.lock().ok().and_then(|mut slot| slot.take()) {
        hook(node);
    }
    Ok(Repaired {
        activity,
        channels: event_channels,
        initial_deadlines,
        initial_deposits,
        initial_splice_events,
        queued_onchain_send_events,
        wallet_started_at_secs,
    })
}

/// A spawned task's output, its panic resumed here; it fails only if its runtime shut down.
async fn joined<T>(task: JoinHandle<T>) -> Result<T, JoinError> {
    task.await.or_else(|error| match error.try_into_panic() {
        Ok(panic) => resume_unwind(panic),
        Err(error) => Err(error),
    })
}

#[cfg(feature = "storage-sqlite")]
enum MnemonicSource {
    DataDir,
    Given(Mnemonic),
}

/// Keeps the data dir's `wallet.lock` held until the store finishes closing and drops.
#[cfg(feature = "storage-sqlite")]
struct LockedStore<S> {
    // Field drop order is significant: `store` drains writes and closes SQLite before `_lock` unlocks.
    store: S,
    _lock: lock::LockFile,
}

#[cfg(feature = "storage-sqlite")]
impl<S: tender_ldk_engine::lightning::util::persist::KVStore>
    tender_ldk_engine::lightning::util::persist::KVStore for LockedStore<S>
{
    fn read(
        &self,
        primary_namespace: &str,
        secondary_namespace: &str,
        key: &str,
    ) -> impl Future<Output = Result<Vec<u8>, tender_ldk_engine::lightning::io::Error>> + 'static + Send
    {
        self.store.read(primary_namespace, secondary_namespace, key)
    }

    fn write(
        &self,
        primary_namespace: &str,
        secondary_namespace: &str,
        key: &str,
        buf: Vec<u8>,
    ) -> impl Future<Output = Result<(), tender_ldk_engine::lightning::io::Error>> + 'static + Send
    {
        self.store
            .write(primary_namespace, secondary_namespace, key, buf)
    }

    fn remove(
        &self,
        primary_namespace: &str,
        secondary_namespace: &str,
        key: &str,
        lazy: bool,
    ) -> impl Future<Output = Result<(), tender_ldk_engine::lightning::io::Error>> + 'static + Send
    {
        self.store
            .remove(primary_namespace, secondary_namespace, key, lazy)
    }

    fn list(
        &self,
        primary_namespace: &str,
        secondary_namespace: &str,
    ) -> impl Future<Output = Result<Vec<String>, tender_ldk_engine::lightning::io::Error>>
    + 'static
    + Send {
        self.store.list(primary_namespace, secondary_namespace)
    }
}

#[cfg(feature = "storage-sqlite")]
impl<S: PaginatedKVStore> PaginatedKVStore for LockedStore<S> {
    fn list_paginated(
        &self,
        primary_namespace: &str,
        secondary_namespace: &str,
        page_token: Option<tender_ldk_engine::lightning::util::persist::PageToken>,
    ) -> impl Future<
        Output = Result<
            tender_ldk_engine::lightning::util::persist::PaginatedListResponse,
            tender_ldk_engine::lightning::io::Error,
        >,
    >
    + 'static
    + Send {
        self.store
            .list_paginated(primary_namespace, secondary_namespace, page_token)
    }
}

#[cfg(feature = "storage-sqlite")]
impl<S: BatchKVStore> BatchKVStore for LockedStore<S> {
    fn write_batch(
        &self,
        ops: Vec<BatchOp>,
    ) -> impl Future<Output = tender_ldk_engine::lightning::io::Result<()>> + 'static + Send {
        self.store.write_batch(ops)
    }
}

/// Run by a start between its pre-lock mnemonic check and its lock, so a test can move a path.
#[cfg(test)]
static BEFORE_LOCK: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>> =
    std::sync::Mutex::new(None);

/// Run by a start between its lock and its first open, so a test can move what a path names.
#[cfg(test)]
static AFTER_LOCK: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>> = std::sync::Mutex::new(None);

/// Run by a start between the node's build and its replay of queued events, so a test can read
/// what the build produced.
#[cfg(test)]
static BEFORE_REPLAY: std::sync::Mutex<Option<BuiltHook>> = std::sync::Mutex::new(None);

/// Run by a start right after `Node::start()` completes (post-reservation reconciliation).
#[cfg(test)]
static AFTER_START: std::sync::Mutex<Option<BuiltHook>> = std::sync::Mutex::new(None);

#[cfg(test)]
type BuiltHook = Box<dyn FnOnce(&Node) + Send>;

impl Wallet {
    /// Builds the node from `settings` and `mnemonic`, with LDK Node's SQLite store in `data_dir`,
    /// and starts it on `runtime`, which must be multi-threaded with its drivers enabled:
    /// LDK Node and the wallet's event loop run on it. `mnemonic` is the one the node's store
    /// was first written with; LDK Node refuses another at the build (spec 02, The mnemonic).
    ///
    /// It first locks `<data_dir>/<network>/` and refuses a legacy `fs_store/` without
    /// `ldk_node_data.sqlite`; it holds the lock inside the opened store until that store and
    /// every in-flight store operation drop (immediately on a failed start or clean [`Self::stop`]
    /// once the node's handles and disconnecting peer tasks drop, or after a fail-stop once all
    /// in-flight store operations end). It resolves a relative `data_dir` against the working
    /// directory once, then canonicalizes it once, and locks and opens every file through that one
    /// path. While the wallet runs, the host keeps `wallet.lock` in place (never unlinked or
    /// replaced), renames or replaces no component of that path, and opens the database only under
    /// this lock.
    ///
    /// `fail_stop` is called once if a write to the node's payment store or to the wallet's lock
    /// records has an unknown outcome: the node then refuses every send with
    /// [`PayError::FailStopped`] and stops itself, and only a fresh start after all in-flight
    /// store operations drop and release the data dir's lock recovers. It runs in the thread whose
    /// write failed, before that thread logs, possibly holding a payment lock or the lock on the
    /// wallet's lock records, or in a `Drop` impl, so it must return or exit the process without
    /// blocking and must not call into the wallet. A panic in it is caught, unless that thread is
    /// already unwinding, when the process aborts.
    ///
    /// # Errors
    ///
    /// The runtime is not multi-threaded or shuts down, the data dir cannot be resolved,
    /// created, canonicalized, made 0700 or locked, its path is not UTF-8, another wallet holds
    /// it, `store.mode` is unreadable, corrupt, bound to
    /// another backend or marks a missing SQLite database ready, a legacy `fs_store/` exists
    /// without `ldk_node_data.sqlite`, LDK Node's store cannot be made 0600 or opened with
    /// verified `WAL` + `FULL` durability, the `tender` namespace schema check or startup repair
    /// fails, or LDK Node fails to build or start.
    #[cfg(feature = "storage-sqlite")]
    pub async fn start(
        settings: &Settings,
        data_dir: &DataDir,
        mnemonic: Mnemonic,
        runtime: Handle,
        fail_stop: impl Fn(&FailStop) + Send + Sync + 'static,
    ) -> Result<Self, StartError> {
        let source = MnemonicSource::Given(mnemonic);
        Self::start_local(settings, data_dir, source, runtime, fail_stop).await
    }

    /// [`Self::start`] with the `mnemonic` file in `<data_dir>/<network>/`, read through the
    /// locked path. A file [`Mnemonic::read`] refuses before the lock leaves the data dir as it was.
    ///
    /// # Errors
    ///
    /// [`StartError::Mnemonic`], or any error of [`Self::start`].
    #[cfg(feature = "storage-sqlite")]
    pub async fn start_from_data_dir(
        settings: &Settings,
        data_dir: &DataDir,
        runtime: Handle,
        fail_stop: impl Fn(&FailStop) + Send + Sync + 'static,
    ) -> Result<Self, StartError> {
        let source = MnemonicSource::DataDir;
        Self::start_local(settings, data_dir, source, runtime, fail_stop).await
    }

    #[cfg(feature = "storage-sqlite")]
    async fn start_local(
        settings: &Settings,
        data_dir: &DataDir,
        source: MnemonicSource,
        runtime: Handle,
        fail_stop: impl Fn(&FailStop) + Send + Sync + 'static,
    ) -> Result<Self, StartError> {
        let dir = data_dir.network_dir(settings.network);
        Self::launched(settings, runtime, move |settings, handle| {
            // Spec 02, The mnemonic: the lock creates the dir, so a refusal must come first.
            if matches!(source, MnemonicSource::DataDir) {
                Mnemonic::read(&dir).map_err(StartError::Mnemonic)?;
            }
            #[cfg(test)]
            if let Some(hook) = BEFORE_LOCK.lock().ok().and_then(|mut slot| slot.take()) {
                hook();
            }
            let lock::Locked { dir, file: lock } = lock::locked(&dir).map_err(StartError::Lock)?;
            #[cfg(test)]
            if let Some(hook) = AFTER_LOCK.lock().ok().and_then(|mut slot| slot.take()) {
                hook();
            }
            // Read through the locked path: the path as given may name another dir by now.
            let mnemonic = match source {
                MnemonicSource::DataDir => Mnemonic::read(&dir).map_err(StartError::Mnemonic)?,
                MnemonicSource::Given(mnemonic) => mnemonic,
            };
            let mode_state = prepare_sqlite_dir(&dir)?;
            restrict_node_sqlite(&dir)?;
            let sqlite = LockedStore {
                store: open_sqlite_store(&dir)?,
                _lock: lock,
            };
            #[cfg(feature = "fault-injection")]
            let sqlite = faults::FaultyStore::from_env(sqlite).map_err(StartError::Faults)?;
            build_and_start(
                settings,
                Some(&dir),
                &mnemonic,
                &handle,
                sqlite,
                mode_state == StoreModeState::Ready,
                || promote_sqlite_ready(&dir, mode_state),
                fail_stop,
            )
            .map(|mut started| {
                if let Some(inner) = started.inner.as_mut() {
                    inner.backing = Some(Backing::LocalSqlite);
                }
                started
            })
            .map_err(|(error, _)| *error)
        })
        .await
    }

    /// Builds the node from `settings` and `mnemonic`, with `store` as LDK Node's and Tender's
    /// shared `PaginatedKVStore`, and starts it on `runtime`, which must be multi-threaded with
    /// its drivers enabled: LDK Node and the wallet's event loop run on it. The host builds
    /// `store`, such as an `io::vss_store::VssStore` from [`Mnemonic::entropy`]; `mnemonic` is
    /// the one it was first written with. [`Self::start_with_vss`] builds a `VssStore` itself.
    ///
    /// Takes and opens no data dir, lock file, or SQLite database, and requires an explicit
    /// [`LogSink`] (`LogSink::Facade` or `LogSink::File` with a path).
    ///
    /// `store` must keep spec 04's contract for a host's own store. Item 1: it is one exclusive
    /// writer session from the build until this wallet is retired for good, and every write or
    /// delete from an earlier instance, its handles and detached work included, is visible or can
    /// never commit. A `VssStore` meets that with spec 05's lease, which [`Self::stop`] leaves
    /// held. After a write or remove reports an error or is abandoned, what it serves before the
    /// next build reads it must be what survives a crash.
    ///
    /// `fail_stop` is called once if a write to the node's payment store or to the wallet's lock
    /// records has an unknown outcome: the node then refuses every send with
    /// [`PayError::FailStopped`] and stops itself, and only a new start recovers. It runs in the
    /// thread whose write failed, before that thread logs, possibly holding a payment lock or the
    /// lock on the wallet's lock records, or in a `Drop` impl, so it must return or exit the
    /// process without blocking and must not call into the wallet. A panic in it is caught, unless
    /// that thread is already unwinding, when the process aborts.
    ///
    /// # Errors
    ///
    /// `settings.log` is `LogSink::File` with no path, the runtime is not multi-threaded or
    /// shuts down, the `tender` namespace schema check or startup repair fails, or LDK Node
    /// fails to build or start.
    pub async fn start_with_store<S: PaginatedKVStore + BatchKVStore + Send + Sync + 'static>(
        settings: &Settings,
        mnemonic: Mnemonic,
        store: S,
        runtime: Handle,
        fail_stop: impl Fn(&FailStop) + Send + Sync + 'static,
    ) -> Result<Self, StartError> {
        if matches!(settings.log, LogSink::File { path: None, .. }) {
            return Err(StartError::DefaultLogSinkWithStore);
        }
        Self::launched(settings, runtime, move |settings, handle| {
            build_and_start(
                settings,
                None,
                &mnemonic,
                &handle,
                store,
                false,
                || Ok(()),
                fail_stop,
            )
            .map(|mut started| {
                if let Some(inner) = started.inner.as_mut() {
                    inner.backing = Some(Backing::Host);
                }
                started
            })
            .map_err(|(error, _)| *error)
        })
        .await
    }

    /// [`Self::start_with_store`] on the `VssStore` that `vss` names, which the wallet builds,
    /// leases and, at [`Self::stop`], releases on `runtime` (spec 05). The store's id derives from
    /// `mnemonic` and the network.
    ///
    /// `on_lease_lost` is called once, on `runtime`, if another instance takes the lease;
    /// [`Self::vss_lease_lost`] then reports it. The callback must not block a Tokio worker
    /// thread. The store panics on that task, so a host that does not build with `panic = "abort"`
    /// must halt or reset the device from the callback.
    ///
    /// Hosts with a bounded blocking pool must reserve headroom beyond concurrent synchronous
    /// `Node` calls for nested `spawn_blocking` work (VSS hostname DNS lookups and RGS graph
    /// updates).
    ///
    /// Without a `FreshnessCell` that has seen the store, only a start that creates the store
    /// lets [`Self::force_close_channel`] through (spec 06).
    ///
    /// # Errors
    ///
    /// The mnemonic gives no store id, the store refuses to open, or any error of
    /// [`Self::start_with_store`]. A failed start releases the lease it took, unless the node it
    /// built may still write.
    #[cfg(feature = "storage-vss")]
    pub async fn start_with_vss(
        settings: &Settings,
        mnemonic: Mnemonic,
        vss: VssConfig,
        runtime: Handle,
        fail_stop: impl Fn(&FailStop) + Send + Sync + 'static,
        on_lease_lost: Arc<dyn Fn(VssLeaseLost) + Send + Sync>,
    ) -> Result<Self, StartError> {
        if matches!(settings.log, LogSink::File { path: None, .. }) {
            return Err(StartError::DefaultLogSinkWithStore);
        }
        let flavor = runtime.runtime_flavor();
        if flavor != RuntimeFlavor::MultiThread {
            return Err(StartError::Runtime { flavor });
        }
        let store = vss
            .open_async(settings.network, &mnemonic, runtime.clone(), on_lease_lost)
            .await?;
        Self::launched(
            settings,
            runtime,
            move |settings, handle| match build_and_start(
                settings,
                None,
                &mnemonic,
                &handle,
                store.clone(),
                false,
                || Ok(()),
                fail_stop,
            ) {
                Ok(mut started) => {
                    if let Some(inner) = started.inner.as_mut() {
                        inner.backing = Some(Backing::Vss(store));
                    }
                    Ok(started)
                }
                Err((error, StartFailureQuiescence::FailStopped)) => {
                    log::warn!("the VSS lease stays held: the node fail-stopped");
                    Err(*error)
                }
                Err((error, StartFailureQuiescence::Quiescent(quiescent))) => {
                    handle.block_on(vss::release(&store, quiescent));
                    Err(*error)
                }
            },
        )
        .await
    }

    async fn launched(
        settings: &Settings,
        runtime: Handle,
        start: impl FnOnce(&Settings, Handle) -> Result<Started, StartError> + Send + 'static,
    ) -> Result<Self, StartError> {
        let flavor = runtime.runtime_flavor();
        if flavor != RuntimeFlavor::MultiThread {
            return Err(StartError::Runtime { flavor });
        }
        let mut started = {
            let settings = settings.clone();
            let handle = runtime.clone();
            joined(runtime.spawn_blocking(move || start(&settings, handle)))
        }
        .await
        .map_err(|source| StartError::Shutdown {
            settings: Box::new(settings.clone()),
            source,
        })??;
        let Some(StartedInner {
            activity,
            backing: Some(backing),
            channels,
            initial_deadlines,
            initial_deposits,
            initial_splice_events,
            kv,
            node,
            queued_onchain_send_events,
            wallet_started_at_secs,
            ..
        }) = started.inner.take()
        else {
            unreachable!("Started holds populated StartedInner and Backing until consumed once")
        };
        let hand_offs = HandOffs::new(settings.stuck_send_after);
        let splice_in_config = SpliceInConfig {
            lsp: settings.lsp.node_id,
            max_splice_in_fee_rate: settings.max_splice_in_fee_rate,
            max_splice_in_fee_share: settings.max_splice_in_fee_share,
        };
        let splice_slot = SpliceSlot::default();
        let index_scan = IndexScanTask::default();
        index_scan.spawn(&runtime, activity.clone(), "initial activity index scan");
        let events = Events::start(
            &runtime,
            Arc::clone(&node),
            kv.clone(),
            StartupState {
                activity: activity.clone(),
                channels,
                deadlines: initial_deadlines,
                hand_offs: hand_offs.clone(),
                index_scan: index_scan.clone(),
                max_activity_entries: settings.max_activity_entries,
                queued_onchain_send_events,
                seen_deposits: initial_deposits,
                splice_events: initial_splice_events,
                wallet_started_at_secs,
            },
            splice_in_config,
            splice_slot.clone(),
        );
        Ok(Self {
            activity,
            network: settings.network,
            kv,
            lsp: settings.lsp.node_id,
            our_to_self_delay: settings.our_to_self_delay,
            max_liquidity_fee: settings.max_liquidity_fee,
            max_routing_fee: settings.max_routing_fee,
            max_splice_in_fee_rate: settings.max_splice_in_fee_rate,
            max_onchain_send_fee_rate: settings.max_onchain_send_fee_rate,
            max_splice_in_fee_share: settings.max_splice_in_fee_share,
            hand_offs,
            rgs_url: settings.rgs_url.clone(),
            runtime,
            node,
            events,
            index_scan,
            splice_slot,
            detached: DetachedTasks::default(),
            store_freshness: backing.freshness(),
            #[cfg(feature = "storage-vss")]
            vss: match backing {
                Backing::Host => None,
                #[cfg(feature = "storage-sqlite")]
                Backing::LocalSqlite => None,
                Backing::Vss(store) => Some(store),
            },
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

    pub(crate) fn lsp_channels(&self) -> Vec<ChannelDetails> {
        self.node
            .list_channels()
            .into_iter()
            .filter(|channel| channel.counterparty.node_id == self.lsp)
            .collect()
    }

    /// Waits on LSP `channels` until one is usable or `RECONNECT` elapses; `waited` is true iff
    /// it slept.
    pub(crate) async fn wait_channels(
        &self,
        mut channels: Vec<ChannelDetails>,
    ) -> Result<Channels, JoinError> {
        let mut deadline = None;
        loop {
            if channels.is_empty() {
                return Ok(Channels::None);
            }
            if channels.iter().any(|channel| channel.is_usable) {
                return Ok(Channels::Usable {
                    waited: deadline.is_some(),
                });
            }
            let now = Instant::now();
            let limit = *deadline.get_or_insert(now + RECONNECT);
            if now >= limit {
                return Ok(Channels::Unusable { waited: RECONNECT });
            }
            // LDK Node raises no event when a channel becomes usable again after a restart.
            joined(self.runtime.spawn(tokio::time::sleep(POLL))).await?;
            channels = self.lsp_channels();
        }
    }

    /// [`Self::wait_channels`] on the LSP channels listed now.
    pub(crate) async fn channels(&self) -> Result<Channels, JoinError> {
        self.wait_channels(self.lsp_channels()).await
    }

    pub fn network(&self) -> Network {
        self.network
    }

    pub fn node_id(&self) -> PublicKey {
        self.node.node_id()
    }

    /// Runs acknowledged 2-phase teardown on the runtime: pauses Phase 2 active work, cancels the
    /// index scan, stops the node, drains detached tasks (racing against fail-stop) while Phase 2
    /// remains open, then closes Phase 2 and drains EOF before deciding VSS lease release.
    #[expect(
        clippy::too_many_lines,
        reason = "keeps the full 2-phase teardown and fail-stop/quiescence state machine in one place"
    )]
    fn shut_down(&mut self) -> Option<JoinHandle<StopOutcome>> {
        let Phase2Shutdown {
            phase2_tx_slot,
            task: phase2_task,
        } = self.events.begin_shutdown()?;
        let node = Arc::clone(&self.node);
        let detached = self.detached.clone();
        let index_scan = self.index_scan.clone();
        #[cfg(feature = "storage-vss")]
        let vss = self.vss.clone();
        Some(self.runtime.spawn(async move {
            let drain_acked = {
                let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
                let sent = {
                    let guard = phase2_tx_slot
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    guard
                        .as_ref()
                        .is_some_and(|tx| tx.send(PostEventWork::Drain(ack_tx)).is_ok())
                };
                if sent {
                    matches!(
                        tokio::time::timeout(PHASE2_STOP_WAIT, ack_rx).await,
                        Ok(Ok(()))
                    )
                } else {
                    false
                }
            };
            index_scan.cancel_and_wait().await;
            let stop_res = node.stop_async().await;

            let finish_phase2 = async |slot: &Phase2TxSlot, task: JoinHandle<bool>| -> bool {
                wait::close_phase2_slot(slot);
                matches!(
                    tokio::time::timeout(PHASE2_STOP_WAIT, task).await,
                    Ok(Ok(true))
                )
            };

            let outcome = if node.fail_stop().is_some() {
                let waited = node.wait_fail_stop_done().await;
                let quiescent =
                    matches!(waited, FailStopWaitOutcome::Completed { quiescent: true });
                let _ = finish_phase2(&phase2_tx_slot, phase2_task).await;
                StopOutcome::NodeFailed {
                    quiescent,
                    source: NodeError::NotRunning,
                }
            } else {
                match stop_res {
                    Err(source) => {
                        let _ = finish_phase2(&phase2_tx_slot, phase2_task).await;
                        StopOutcome::NodeFailed {
                            quiescent: node.quiescent_for_lease_release(),
                            source,
                        }
                    }
                    Ok(engine_quiescent) => {
                        // Keep `phase2_tx_slot` open while detached tasks drain so a late
                        // reservation rollback still delivers its commit cleanly.
                        let detached_res = tokio::select! {
                            biased;
                            waited = node.wait_fail_stop_done() => Err(Some(waited)),
                            drained = detached.wait_idle_within(DETACHED_STOP_WAIT) => {
                                if node.fail_stop().is_some() {
                                    Err(Some(node.wait_fail_stop_done().await))
                                } else {
                                    Ok(drained)
                                }
                            }
                        };
                        match detached_res {
                            Err(Some(waited)) => {
                                let quiescent = matches!(
                                    waited,
                                    FailStopWaitOutcome::Completed { quiescent: true }
                                );
                                let _ = finish_phase2(&phase2_tx_slot, phase2_task).await;
                                StopOutcome::NodeFailed {
                                    quiescent,
                                    source: NodeError::NotRunning,
                                }
                            }
                            Err(None) => unreachable!("fail-stop arm always carries outcome"),
                            Ok(Err(remaining)) => {
                                let _ = finish_phase2(&phase2_tx_slot, phase2_task).await;
                                StopOutcome::DetachedTimedOut { remaining }
                            }
                            Ok(Ok(())) => {
                                let phase2_ok = finish_phase2(&phase2_tx_slot, phase2_task).await;
                                if node.fail_stop().is_some() {
                                    let waited = node.wait_fail_stop_done().await;
                                    let quiescent = matches!(
                                        waited,
                                        FailStopWaitOutcome::Completed { quiescent: true }
                                    );
                                    StopOutcome::NodeFailed {
                                        quiescent,
                                        source: NodeError::NotRunning,
                                    }
                                } else {
                                    StopOutcome::Drained {
                                        quiescent: engine_quiescent && drain_acked && phase2_ok,
                                    }
                                }
                            }
                        }
                    }
                }
            };
            #[cfg(feature = "storage-vss")]
            if let Some(store) = vss {
                if node.fail_stop().is_some() {
                    log::warn!("the VSS lease stays held: the node fail-stopped");
                } else {
                    let release_ok = matches!(outcome, StopOutcome::Drained { quiescent: true });
                    vss::release(&store, release_ok).await;
                }
            }
            outcome
        }))
    }

    /// The lease this wallet's VSS store lost to another instance, after which the host must
    /// halt (spec 05). `None` while it is held, and on any other store.
    #[cfg(feature = "storage-vss")]
    pub fn vss_lease_lost(&self) -> Option<VssLeaseLost> {
        self.vss.as_ref().and_then(VssStore::lease_lost)
    }

    /// Runs acknowledged two-phase shutdown: pauses Phase 2 active work (up to 10 s), cancels the
    /// activity index scan (up to 2 s), runs the node's async stop sequence (up to 5 s for
    /// cancellable tasks, 5 s per background task, 30 s for the background processor, and 30 s for
    /// persister tasks), on a healthy stop waits up to 10 s for the writes that calls already made
    /// left running (a receive's buy and record, a send or bump on chain, a recovery sweep, and the
    /// removal of an earlier send's failure) while Phase 2 stays open, and then closes the Phase 2
    /// channel and waits up to 10 s for it to drain to EOF. When started on a local data dir,
    /// `wallet.lock` is released once the local SQLite store finishes draining its writes, closes
    /// the database, and drops (on a clean stop once the node's handles and any disconnecting peer
    /// tasks drop, or after an unquiescent stop or fail-stop once every in-flight store operation
    /// drops).
    ///
    /// Once the node has fail-stopped (before `stop`, during the node's stop sequence, or during
    /// the detached-write drain), this skips any remaining detached-write wait and lease release,
    /// awaits the node's fail-stop task to completion (provided the host's fail-stop handler
    /// returns without blocking), and returns [`StopError::Node`] with `NotRunning`. Inspect
    /// [`StopError::is_quiescent`] to distinguish a quiescent fail-stop completion from a timed-out
    /// or aborted one; node quiescence is separate from any unrelated tasks the host spawned on
    /// the same runtime.
    ///
    /// A wallet started with [`Self::start_with_vss`] then releases its lease, only if the node
    /// stopped without fail-stopping, with every task joined, and those writes ended. Otherwise,
    /// or if the release fails, the lease stays held and the failure is logged.
    ///
    /// # Errors
    ///
    /// The event loop ended on an error, before or while it was told to stop; LDK Node fails to
    /// stop, has fail-stopped, or stopped unquiescently; those writes outlast the wait; or the
    /// runtime shuts down first. Each failure of the node's stop, a fail-stop's included, and of
    /// the wait also carries how the loop ended.
    pub async fn stop(mut self) -> Result<(), StopError> {
        let Some(shutting_down) = self.shut_down() else {
            return Ok(());
        };
        let stopped = joined(shutting_down).await;
        StopError::of(stopped, self.events.unhandled())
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
    use std::collections::btree_map::Entry;

    use tender_ldk_engine::lightning::io;
    use tender_ldk_engine::lightning::util::persist::{
        KVStoreSync, PageToken, PaginatedKVStoreSync, PaginatedKVStoreSyncWrapper,
        PaginatedListResponse,
    };

    use super::*;
    use crate::temp_data_dir::TempDataDir;
    use tender_ldk_engine::lightning::events::PaymentFailureReason;

    /// The handler these tests start with: none fails a payment-store write.
    #[expect(
        clippy::disallowed_methods,
        reason = "a test's report before it aborts"
    )]
    pub(crate) fn unexpected_fail_stop(stop: &FailStop) {
        use std::io::Write;

        // `std::io::stderr` escapes libtest's capture, which `abort` would never print.
        let report = format!("unexpected fail-stop: {stop}: {}\n", stop.cause);
        let _ = std::io::stderr().write_all(report.as_bytes());
        // The node catches a panic in its handler, which would let the test pass.
        std::process::abort();
    }

    pub(crate) fn settings() -> Settings {
        Settings {
            network: Network::Regtest,
            esplora_url: "http://127.0.0.1:3002".parse().unwrap(),
            esplora_limits: EsploraLimits::default(),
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
            rgs_timeout: None,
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
    fn our_to_self_delay_defaults_to_1440_and_passes_through_to_ldk_node() {
        assert_eq!(config(&settings(), None).our_to_self_delay, Some(1_440));
        let custom = Settings {
            our_to_self_delay: ToSelfDelay::new(288).unwrap(),
            ..settings()
        };
        assert_eq!(config(&custom, None).our_to_self_delay, Some(288));
    }

    #[test]
    fn a_close_is_limited_to_25_sat_per_vb_with_the_claimed_htlc_exception_on_by_default() {
        assert_eq!(
            close_bump_config(&settings()),
            CloseBumpConfig {
                max_fee_rate_sat_per_kwu: Some(6_250),
                allow_above_limit_for_claimed_htlcs: true,
            }
        );
    }

    #[test]
    fn the_close_fee_limit_reaches_ldk_node_in_sat_per_kwu_saturated_to_32_bits() {
        for (sat_per_vb, sat_per_kwu) in [
            ("1", 253),
            ("40", 10_000),
            ("17179869", 4_294_967_250),
            ("17179870", u32::MAX),
            ("18446744073709551615", u32::MAX),
        ] {
            let custom = Settings {
                max_close_fee_rate: sat_per_vb.parse().unwrap(),
                allow_close_fee_above_limit: false,
                ..settings()
            };
            assert_eq!(
                close_bump_config(&custom),
                CloseBumpConfig {
                    max_fee_rate_sat_per_kwu: Some(sat_per_kwu),
                    allow_above_limit_for_claimed_htlcs: false,
                },
                "{sat_per_vb} sat/vB"
            );
        }
    }

    #[test]
    fn a_sweep_is_limited_to_25_sat_per_vb_and_30_percent_by_default() {
        assert_eq!(
            sweep_config(&settings()),
            SweepConfig {
                max_fee_rate_sat_per_kwu: Some(6_250),
                max_fee_percent: Some(SweepFeePercent::new(30).unwrap()),
            }
        );
    }

    #[test]
    fn the_sweep_fee_limit_reaches_ldk_node_in_sat_per_kwu_saturated_to_32_bits() {
        for (sat_per_vb, sat_per_kwu, share) in [
            ("1", 253, 1_u8),
            ("25", 6_250, 30),
            ("17179869", 4_294_967_250, 99),
            ("17179870", u32::MAX, 50),
            ("18446744073709551615", u32::MAX, 10),
        ] {
            let custom = Settings {
                max_sweep_fee_rate: sat_per_vb.parse().unwrap(),
                max_sweep_fee_share: MaxSweepFeeShare::new(share).unwrap(),
                ..settings()
            };
            assert_eq!(
                sweep_config(&custom),
                SweepConfig {
                    max_fee_rate_sat_per_kwu: Some(sat_per_kwu),
                    max_fee_percent: Some(SweepFeePercent::new(share).unwrap()),
                },
                "{sat_per_vb} sat/vB, {share}%"
            );
        }
    }

    #[test]
    fn zero_conf_is_trusted_to_the_lsp_alone() {
        assert_eq!(
            config(&settings(), None).trusted_peers_0conf,
            vec![settings().lsp.node_id]
        );
    }

    #[test]
    fn inbound_channels_are_accepted_from_the_lsp_alone_and_only_with_zero_fee_commitments() {
        let config = config(&settings(), None);
        assert_eq!(
            config.inbound_channel_peer_allowlist,
            Some(vec![settings().lsp.node_id])
        );
        assert_eq!(
            config.zero_fee_commitments_policy,
            ZeroFeeCommitmentsPolicy::RequiredForInbound
        );
    }

    #[test]
    fn no_on_chain_reserve_is_held_for_the_lsp() {
        let anchors = config(&settings(), None).anchor_channels_config;
        assert_eq!(anchors.per_channel_reserve_sats, 0);
    }

    #[test]
    fn a_close_of_the_channel_is_not_left_to_the_lsp_to_confirm() {
        let anchors = config(&settings(), None).anchor_channels_config;
        assert_eq!(anchors.trusted_peers_no_reserve, Vec::new());
    }

    #[test]
    fn zero_fee_commitments_are_accepted() {
        assert!(
            config(&settings(), None)
                .anchor_channels_config
                .enable_zero_fee_commitments
        );
    }

    #[test]
    fn the_on_chain_sync_takes_transactions_raw_under_bounds_no_payer_can_stop_it_with() {
        let config = esplora_sync_config(EsploraLimits::default(), None, None);
        assert_eq!(config.onchain_wallet_tx_source, EsploraTxSource::Raw);
        assert_eq!(config.onchain_wallet_sync_concurrency, 4);
        assert_eq!(
            config.background_sync_config,
            Some(BackgroundSyncConfig::default())
        );
        assert_eq!(
            config
                .background_sync_config
                .unwrap()
                .onchain_wallet_sync_interval_secs,
            80
        );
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
    fn esplora_limits_and_sync_interval_override_the_defaults() {
        let limits = EsploraLimits::new(
            EsploraSyncConcurrency::new(1).unwrap(),
            TxPrevoutBudget::new(1_048_576).unwrap(),
            4_194_304,
        )
        .unwrap()
        .with_max_response_bytes(1_048_576)
        .unwrap();
        let config = esplora_sync_config(
            limits,
            Some(LightningSyncInterval::new(11).unwrap()),
            Some(OnchainSyncInterval::new(10).unwrap()),
        );
        assert_eq!(config.onchain_wallet_tx_source, EsploraTxSource::Raw);
        assert_eq!(config.onchain_wallet_sync_concurrency, 1);
        assert_eq!(
            config.background_sync_config,
            Some(BackgroundSyncConfig {
                lightning_wallet_sync_interval_secs: 11,
                onchain_wallet_sync_interval_secs: 10,
                ..BackgroundSyncConfig::default()
            })
        );
        assert_eq!(
            config.response_limits,
            EsploraResponseLimits {
                max_redirects: Some(0),
                max_raw_response_size: Some(4_194_304),
                max_response_size: Some(1_048_576),
                max_error_message_len: Some(512),
                max_history_prevout_bytes: Some(1_048_576),
                max_history_page_prevout_bytes: Some(4_194_304),
            }
        );
    }

    #[test]
    fn each_sync_interval_leaves_the_other_wallets_default() {
        let intervals = |lightning, onchain| {
            esplora_sync_config(EsploraLimits::default(), lightning, onchain)
                .background_sync_config
                .map(|background| {
                    (
                        background.lightning_wallet_sync_interval_secs,
                        background.onchain_wallet_sync_interval_secs,
                    )
                })
        };
        let lightning = LightningSyncInterval::new(11).unwrap();
        let onchain = OnchainSyncInterval::new(12).unwrap();
        assert_eq!(intervals(Some(lightning), None), Some((11, 80)));
        assert_eq!(intervals(None, Some(onchain)), Some((30, 12)));
    }

    /// BIP39's first English test vector, entropy 0x00 x 16.
    pub(crate) fn vector() -> Mnemonic {
        "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about"
            .parse()
            .unwrap()
    }

    #[test]
    fn a_runtime_that_is_not_multi_threaded_is_refused() {
        let data_dir: DataDir = "/wallet".parse().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let started = runtime.block_on(Wallet::start(
            &settings(),
            &data_dir,
            vector(),
            runtime.handle().clone(),
            unexpected_fail_stop,
        ));
        assert!(matches!(
            started,
            Err(StartError::Runtime {
                flavor: RuntimeFlavor::CurrentThread
            })
        ));
    }

    #[test]
    fn a_start_on_a_locked_data_dir_is_refused_before_the_store_is_opened() {
        let dir = TempDataDir::new("locked-start");
        let settings = settings();
        let _held = lock::locked(&dir.0).unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread().build().unwrap();
        let started = runtime.block_on(Wallet::start(
            &settings,
            &dir.data_dir(),
            vector(),
            runtime.handle().clone(),
            unexpected_fail_stop,
        ));
        let lock_file = dir.0.file(lock::LOCK_FILE).display().to_string();
        assert!(
            matches!(started, Err(StartError::Lock(LockError::InUse { path })) if path == lock_file)
        );
        assert!(
            !dir.0
                .file(tender_ldk_engine::io::sqlite_store::SQLITE_DB_FILE_NAME)
                .exists()
        );
        assert!(!dir.0.file(store_mode::FILE).exists());
    }

    #[test]
    fn a_data_dir_is_free_once_a_start_fails_before_the_store_is_open() {
        let dir = TempDataDir::new("unopenable-store");
        let settings = settings();
        std::fs::create_dir_all(
            dir.0
                .file(tender_ldk_engine::io::sqlite_store::SQLITE_DB_FILE_NAME),
        )
        .unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread().build().unwrap();
        let started = runtime.block_on(Wallet::start(
            &settings,
            &dir.data_dir(),
            vector(),
            runtime.handle().clone(),
            unexpected_fail_stop,
        ));
        assert!(matches!(started, Err(StartError::NodeStoreMode { .. })));
        assert!(lock::locked(&dir.0).is_ok());
    }

    #[test]
    fn restrict_node_sqlite_tightens_existing_db_and_sidecars_to_0600() {
        use std::fs::Permissions;
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDataDir::new("sqlite-mode-tighten");
        std::fs::create_dir_all(dir.0.as_ref()).unwrap();
        let file = tender_ldk_engine::io::sqlite_store::SQLITE_DB_FILE_NAME;
        let paths = [
            dir.0.file(file),
            dir.0.file(&format!("{file}-wal")),
            dir.0.file(&format!("{file}-shm")),
            dir.0.file(&format!("{file}-journal")),
        ];
        for path in &paths {
            std::fs::write(path, b"").unwrap();
            std::fs::set_permissions(path, Permissions::from_mode(0o644)).unwrap();
        }
        restrict_node_sqlite(&dir.0).unwrap();
        for path in &paths {
            let mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn a_data_dir_is_free_when_opening_sqlite_store_fails() {
        let dir = TempDataDir::new("sqlite-open-fail");
        let settings = settings();
        std::fs::create_dir_all(&dir.0).unwrap();
        let sqlite_path = dir
            .0
            .file(tender_ldk_engine::io::sqlite_store::SQLITE_DB_FILE_NAME);
        std::fs::write(&sqlite_path, b"not a sqlite database").unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread().build().unwrap();
        let started = runtime.block_on(Wallet::start(
            &settings,
            &dir.data_dir(),
            vector(),
            runtime.handle().clone(),
            unexpected_fail_stop,
        ));
        assert!(matches!(
            started,
            Err(StartError::OpenNodeStore { path, .. })
                if path == sqlite_path.display().to_string()
        ));
        assert!(lock::locked(&dir.0).is_ok());
    }

    #[test]
    fn a_failed_start_after_opening_sqlite_releases_wallet_lock() {
        let dir = TempDataDir::new("store-open");
        let settings = Settings {
            esplora_url: "http://127.0.0.1:1".parse().unwrap(),
            ..settings()
        };
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let started = runtime.block_on(Wallet::start(
            &settings,
            &dir.data_dir(),
            vector(),
            runtime.handle().clone(),
            unexpected_fail_stop,
        ));
        assert!(refused_with_no_chain_source(&started));
        assert!(lock::locked(&dir.0).is_ok());
    }

    #[test]
    fn a_start_refuses_when_tender_namespace_was_wiped_from_a_ready_store() {
        let dir = TempDataDir::new("tender-wiped-ready");
        let settings = Settings {
            esplora_url: "http://127.0.0.1:1".parse().unwrap(),
            ..settings()
        };
        std::fs::create_dir_all(&dir.0).unwrap();
        let sqlite = open_sqlite_store(&dir.0).unwrap();
        drop(sqlite);
        store_mode::write(
            &dir.0,
            &store_mode::StoreMode {
                backend: StoreBackend::Sqlite,
                state: StoreModeState::Ready,
            },
        )
        .unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let started = runtime.block_on(Wallet::start(
            &settings,
            &dir.data_dir(),
            vector(),
            runtime.handle().clone(),
            unexpected_fail_stop,
        ));
        assert!(matches!(
            started,
            Err(StartError::Kv(KvError::TenderNamespaceMissing {
                evidence: WipeEvidence::StoreModeReady
            }))
        ));
    }

    #[test]
    fn sqlite_durability_mismatches_map_to_named_pragma_errors() {
        use tender_ldk_engine::io::sqlite_store::DurabilityModeError;

        let journal_err = map_sqlite_open_error(
            "/wallet/ldk_node_data.sqlite".to_string(),
            io::Error::new(
                io::ErrorKind::Other,
                DurabilityModeError::JournalModeMismatch {
                    requested: "wal",
                    effective: "delete".to_string(),
                },
            ),
        );
        assert!(matches!(
            journal_err,
            StartError::SqliteDurability {
                pragma: "journal_mode",
                requested,
                effective,
                ..
            } if requested == "wal" && effective == "delete"
        ));

        let sync_err = map_sqlite_open_error(
            "/wallet/ldk_node_data.sqlite".to_string(),
            io::Error::new(
                io::ErrorKind::Other,
                DurabilityModeError::SynchronousMismatch {
                    requested: "FULL",
                    requested_code: 2,
                    effective_code: 1,
                },
            ),
        );
        assert!(matches!(
            sync_err,
            StartError::SqliteDurability {
                pragma: "synchronous",
                requested,
                effective,
                ..
            } if requested == "FULL (2)" && effective == "NORMAL (1)"
        ));
    }

    #[test]
    fn a_start_refuses_a_legacy_fs_store_without_sqlite_and_leaves_the_dir_free() {
        let dir = TempDataDir::new("legacy-fs-store");
        let settings = settings();
        let fs_store = dir.0.file("fs_store");
        std::fs::create_dir_all(&fs_store).unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread().build().unwrap();
        let started = runtime.block_on(Wallet::start(
            &settings,
            &dir.data_dir(),
            vector(),
            runtime.handle().clone(),
            unexpected_fail_stop,
        ));
        assert!(matches!(
            started,
            Err(StartError::LegacyStore { path, sqlite_path })
                if path == fs_store.display().to_string()
                    && sqlite_path
                        == dir
                            .0
                            .file(tender_ldk_engine::io::sqlite_store::SQLITE_DB_FILE_NAME)
                            .display()
                            .to_string()
        ));
        assert!(!dir.0.file("wallet.sqlite").exists());
        assert!(!dir.0.file(store_mode::FILE).exists());
        assert!(
            !dir.0
                .file(tender_ldk_engine::io::sqlite_store::SQLITE_DB_FILE_NAME)
                .exists()
        );
        assert!(lock::locked(&dir.0).is_ok());
    }

    #[test]
    fn a_data_dir_with_looser_permissions_is_tightened_to_0700_on_start() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDataDir::new("dir-mode-0700");
        let settings = Settings {
            esplora_url: "http://127.0.0.1:1".parse().unwrap(),
            ..settings()
        };
        std::fs::create_dir_all(&dir.0).unwrap();
        std::fs::set_permissions(&dir.0, std::fs::Permissions::from_mode(0o755)).unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let started = Wallet::start(
                &settings,
                &dir.data_dir(),
                vector(),
                runtime.handle().clone(),
                unexpected_fail_stop,
            )
            .await;
            assert!(refused_with_no_chain_source(&started));
        });
        let mode = std::fs::metadata(&dir.0).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }

    #[test]
    fn a_start_refuses_store_mode_for_another_backend_naming_both() {
        let dir = TempDataDir::new("store-mode-mismatch");
        let settings = settings();
        std::fs::create_dir_all(&dir.0).unwrap();
        let recorded = StoreBackend::Vss {
            url: "https://vss.example.com".to_string(),
            store_id: "store-1".to_string(),
        };
        store_mode::write(
            &dir.0,
            &store_mode::StoreMode {
                backend: recorded.clone(),
                state: StoreModeState::Ready,
            },
        )
        .unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread().build().unwrap();
        let started = runtime.block_on(Wallet::start(
            &settings,
            &dir.data_dir(),
            vector(),
            runtime.handle().clone(),
            unexpected_fail_stop,
        ));
        assert!(matches!(
            started,
            Err(StartError::StoreMode(StoreModeError::BackendMismatch {
                configured: StoreBackend::Sqlite,
                recorded: found,
                ..
            })) if found == recorded
        ));
        assert!(
            !dir.0
                .file(tender_ldk_engine::io::sqlite_store::SQLITE_DB_FILE_NAME)
                .exists()
        );
        assert!(lock::locked(&dir.0).is_ok());
    }

    #[test]
    fn a_start_refuses_ready_sqlite_store_mode_when_database_is_missing_without_recreating_it() {
        let dir = TempDataDir::new("store-mode-ready-missing-db");
        let settings = settings();
        std::fs::create_dir_all(&dir.0).unwrap();
        store_mode::write(
            &dir.0,
            &store_mode::StoreMode {
                backend: StoreBackend::Sqlite,
                state: StoreModeState::Ready,
            },
        )
        .unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread().build().unwrap();
        let started = runtime.block_on(Wallet::start(
            &settings,
            &dir.data_dir(),
            vector(),
            runtime.handle().clone(),
            unexpected_fail_stop,
        ));
        let sqlite_path = dir
            .0
            .file(tender_ldk_engine::io::sqlite_store::SQLITE_DB_FILE_NAME);
        assert!(matches!(
            started,
            Err(StartError::StoreMode(StoreModeError::StoreMissing { store_path, .. }))
                if store_path == sqlite_path.display().to_string()
        ));
        assert!(!sqlite_path.exists());
        assert!(lock::locked(&dir.0).is_ok());
    }

    #[test]
    fn a_start_resumes_initializing_sqlite_store_mode_and_promotes_to_ready() {
        let dir = TempDataDir::new("store-mode-resume-init");
        let settings = Settings {
            esplora_url: "http://127.0.0.1:1".parse().unwrap(),
            ..settings()
        };
        std::fs::create_dir_all(&dir.0).unwrap();
        store_mode::write(
            &dir.0,
            &store_mode::StoreMode {
                backend: StoreBackend::Sqlite,
                state: StoreModeState::Initializing,
            },
        )
        .unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let started = Wallet::start(
                &settings,
                &dir.data_dir(),
                vector(),
                runtime.handle().clone(),
                unexpected_fail_stop,
            )
            .await;
            assert!(refused_with_no_chain_source(&started));
        });
        assert_eq!(
            store_mode::read(&dir.0).unwrap(),
            Some(store_mode::StoreMode {
                backend: StoreBackend::Sqlite,
                state: StoreModeState::Ready,
            })
        );
    }

    #[test]
    fn a_start_with_corrupt_store_mode_is_refused_and_leaves_the_dir_free() {
        let dir = TempDataDir::new("store-mode-corrupt");
        let settings = settings();
        std::fs::create_dir_all(&dir.0).unwrap();
        std::fs::write(dir.0.file(store_mode::FILE), "version=99\n").unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread().build().unwrap();
        let started = runtime.block_on(Wallet::start(
            &settings,
            &dir.data_dir(),
            vector(),
            runtime.handle().clone(),
            unexpected_fail_stop,
        ));
        assert!(matches!(
            started,
            Err(StartError::StoreMode(StoreModeError::Corrupt {
                source: StoreModeParseError::UnsupportedVersion {
                    found: 99,
                    known: 1
                },
                ..
            }))
        ));
        assert!(lock::locked(&dir.0).is_ok());
    }

    #[test]
    fn ldk_nodes_sqlite_store_is_its_owners_alone_even_if_it_was_not() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDataDir::new("node-sqlite-mode");
        let settings = Settings {
            esplora_url: "http://127.0.0.1:1".parse().unwrap(),
            ..settings()
        };
        let sqlite_path = dir
            .0
            .file(tender_ldk_engine::io::sqlite_store::SQLITE_DB_FILE_NAME);
        std::fs::create_dir_all(&dir.0).unwrap();
        std::fs::write(&sqlite_path, []).unwrap();
        std::fs::set_permissions(&sqlite_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let started = Wallet::start(
                &settings,
                &dir.data_dir(),
                vector(),
                runtime.handle().clone(),
                unexpected_fail_stop,
            )
            .await;
            assert!(refused_with_no_chain_source(&started));
        });
        let mode = std::fs::metadata(&sqlite_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn a_legacy_store_check_error_is_reported_rather_than_ignored() {
        use std::os::unix::fs::symlink;
        let dir = TempDataDir::new("legacy-fs-store-eloop");
        std::fs::create_dir_all(dir.0.as_ref()).unwrap();
        let fs_store = dir.0.file("fs_store");
        symlink(&fs_store, &fs_store).unwrap();
        let err = check_no_legacy_fs_store(&dir.0).unwrap_err();
        assert!(
            matches!(
                &err,
                StartError::NodeStoreCheck { path, source }
                    if path == &fs_store.display().to_string()
                        && source.kind() != std::io::ErrorKind::NotFound
                        && source.raw_os_error().is_some()
            ),
            "{err:?}"
        );
    }

    #[test]
    fn node_store_mode_error_names_the_failing_companion_file() {
        use std::os::unix::fs::symlink;
        let dir = TempDataDir::new("node-sqlite-wal-eloop");
        std::fs::create_dir_all(dir.0.as_ref()).unwrap();
        let wal = dir.0.file(&format!(
            "{}-wal",
            tender_ldk_engine::io::sqlite_store::SQLITE_DB_FILE_NAME
        ));
        symlink(&wal, &wal).unwrap();
        let err = restrict_node_sqlite(&dir.0).unwrap_err();
        assert!(
            matches!(
                &err,
                StartError::NodeStoreMode { path, source }
                    if path == &wal.display().to_string()
                        && source.kind() != std::io::ErrorKind::NotFound
                        && source.raw_os_error().is_some()
            ),
            "{err:?}"
        );
    }

    /// LDK Node built in `dir` from `mnemonic`, with nothing to connect to.
    fn built(dir: &NetworkDir, mnemonic: &Mnemonic) -> Result<Node, BuildError> {
        let settings = settings();
        let config = config(&settings, Some(dir));
        let mut builder = Builder::from_config(config);
        builder.set_chain_source_esplora("http://127.0.0.1:1".to_string(), None);
        builder.build(mnemonic.entropy())
    }

    #[test]
    fn a_node_built_from_one_mnemonic_refuses_another() {
        let dir = TempDataDir::new("other-mnemonic");
        let first = Mnemonic::create(&dir.0).unwrap();
        drop(built(&dir.0, &first).unwrap());
        assert!(matches!(
            built(&dir.0, &vector()),
            Err(BuildError::WalletSetupFailed)
        ));
        assert!(built(&dir.0, &first).is_ok());
    }

    /// Whether `started` is LDK Node's refusal to start with no chain source answering. Its start
    /// asks for fee rates and, as zero-fee commitments are on, for `submitpackage` together, and
    /// fails with whichever fails first (LDK Node `src/chain/mod.rs:355-362` at `c3eb0b6`).
    fn refused_with_no_chain_source(started: &Result<Wallet, StartError>) -> bool {
        matches!(
            started,
            Err(StartError::Start {
                source: NodeError::ConnectionFailed | NodeError::FeerateEstimationUpdateFailed,
                ..
            })
        )
    }

    /// Set in the child process a test that changes the working directory runs in.
    const CHILD: &str = "TENDER_NODE_TEST_CHILD";

    /// Whether this is `test`'s child process; if not, runs `test` alone in one, which must pass.
    fn in_child(test: &str) -> bool {
        if std::env::var_os(CHILD).is_some() {
            return true;
        }
        let (child, first) = {
            use std::io::Read as _;

            let _spawning = lock::SPAWNING
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([test, "--exact", "--test-threads=1"])
                .env(CHILD, "1")
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            // The child may release the locks it shares after `spawn` returns, but before it
            // runs: its first byte comes after.
            let mut first = [0; 1];
            let read = child.stdout.as_mut().unwrap().read(&mut first).unwrap();
            (child, first[..read].to_vec())
        };
        let output = child.wait_with_output().unwrap();
        let stdout = [first, output.stdout].concat();
        let stdout = String::from_utf8_lossy(&stdout);
        assert!(
            output.status.success() && stdout.contains("test result: ok. 1 passed"),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        false
    }

    /// A fresh directory of this process's for a child test's own trees.
    fn child_root(test: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("tender-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root.canonicalize().unwrap()
    }

    /// Starts on `data_dir` with no chain source answering, running `after_lock` between the
    /// lock and the first open.
    fn start_moving(
        data_dir: &str,
        after_lock: impl FnOnce() + Send + 'static,
    ) -> Result<Wallet, StartError> {
        *AFTER_LOCK.lock().unwrap() = Some(Box::new(after_lock));
        let settings = Settings {
            esplora_url: "http://127.0.0.1:1".parse().unwrap(),
            ..settings()
        };
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(Wallet::start(
            &settings,
            &data_dir.parse().unwrap(),
            vector(),
            runtime.handle().clone(),
            unexpected_fail_stop,
        ))
    }

    /// Whether the regtest wallet in data dir `under` has LDK Node's database.
    fn holds_store(under: &std::path::Path) -> bool {
        under
            .join("regtest")
            .join(tender_ldk_engine::io::sqlite_store::SQLITE_DB_FILE_NAME)
            .exists()
    }

    #[test]
    fn a_working_directory_changed_after_the_lock_opens_no_other_store() {
        if !in_child("tests::a_working_directory_changed_after_the_lock_opens_no_other_store") {
            return;
        }
        let root = child_root("cwd-moved");
        let (x, y) = (root.join("x"), root.join("y"));
        std::fs::create_dir_all(&x).unwrap();
        std::fs::create_dir_all(&y).unwrap();
        let other: DataDir = y.join("w").display().to_string().parse().unwrap();
        let _other = lock::locked(&other.network_dir(Network::Regtest)).unwrap();
        std::env::set_current_dir(&x).unwrap();
        let moved = y.clone();
        let started = start_moving("w", move || std::env::set_current_dir(moved).unwrap());
        assert!(refused_with_no_chain_source(&started));
        assert!(holds_store(&x.join("w")));
        assert!(!holds_store(&y.join("w")));
        std::env::set_current_dir(&root).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_link_retargeted_after_the_lock_opens_no_other_store() {
        if !in_child("tests::a_link_retargeted_after_the_lock_opens_no_other_store") {
            return;
        }
        let root = child_root("link-moved");
        let (x, y, link) = (root.join("x"), root.join("y"), root.join("link"));
        std::fs::create_dir_all(&x).unwrap();
        std::fs::create_dir_all(&y).unwrap();
        std::os::unix::fs::symlink(&x, &link).unwrap();
        let other: DataDir = y.join("w").display().to_string().parse().unwrap();
        let _other = lock::locked(&other.network_dir(Network::Regtest)).unwrap();
        let (moved, target) = (link.clone(), y.clone());
        let started = start_moving(&link.join("w").display().to_string(), move || {
            std::fs::remove_file(&moved).unwrap();
            std::os::unix::fs::symlink(target, moved).unwrap();
        });
        assert!(refused_with_no_chain_source(&started));
        assert!(holds_store(&x.join("w")));
        assert!(!holds_store(&y.join("w")));
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// The node id a start from data dir `data_dir` builds, with no chain source answering.
    fn built_from_data_dir(
        data_dir: &str,
        after_lock: impl FnOnce() + Send + 'static,
    ) -> PublicKey {
        let (built, node_id) = std::sync::mpsc::channel();
        *AFTER_LOCK.lock().unwrap() = Some(Box::new(after_lock));
        *BEFORE_REPLAY.lock().unwrap() = Some(Box::new(move |node: &Node| {
            built.send(node.node_id()).unwrap();
        }));
        let settings = Settings {
            esplora_url: "http://127.0.0.1:1".parse().unwrap(),
            ..settings()
        };
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let started = runtime.block_on(Wallet::start_from_data_dir(
            &settings,
            &data_dir.parse().unwrap(),
            runtime.handle().clone(),
            unexpected_fail_stop,
        ));
        assert!(refused_with_no_chain_source(&started));
        node_id.try_recv().unwrap()
    }

    #[test]
    fn a_link_retargeted_after_the_lock_reads_the_locked_dirs_mnemonic() {
        if !in_child("tests::a_link_retargeted_after_the_lock_reads_the_locked_dirs_mnemonic") {
            return;
        }
        let root = child_root("link-moved-mnemonic");
        let (x, y, link) = (root.join("x"), root.join("y"), root.join("link"));
        let network_dir = |under: &std::path::Path| {
            let data_dir: DataDir = under.join("w").display().to_string().parse().unwrap();
            data_dir.network_dir(Network::Regtest)
        };
        let locked = Mnemonic::create(&network_dir(&x)).unwrap();
        let other = Mnemonic::create(&network_dir(&y)).unwrap();
        let control = root.join("control");
        locked.write(&network_dir(&control)).unwrap();
        assert!(!locked.words().eq(other.words()));
        std::os::unix::fs::symlink(&x, &link).unwrap();
        let (moved, target) = (link.clone(), y.clone());
        let node_id = built_from_data_dir(&link.join("w").display().to_string(), move || {
            std::fs::remove_file(&moved).unwrap();
            std::os::unix::fs::symlink(target, moved).unwrap();
        });
        let expected = built_from_data_dir(&control.join("w").display().to_string(), || {});
        assert_eq!(node_id, expected);
        assert!(!holds_store(&y.join("w")));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_link_retargeted_before_the_lock_reads_the_locked_dirs_mnemonic() {
        if !in_child("tests::a_link_retargeted_before_the_lock_reads_the_locked_dirs_mnemonic") {
            return;
        }
        let root = child_root("link-moved-before-lock");
        let (x, y, link) = (root.join("x"), root.join("y"), root.join("link"));
        let network_dir = |under: &std::path::Path| {
            let data_dir: DataDir = under.join("w").display().to_string().parse().unwrap();
            data_dir.network_dir(Network::Regtest)
        };
        let first = Mnemonic::create(&network_dir(&x)).unwrap();
        let second = Mnemonic::create(&network_dir(&y)).unwrap();
        let control_y = root.join("control-y");
        second.write(&network_dir(&control_y)).unwrap();
        assert!(!first.words().eq(second.words()));
        std::os::unix::fs::symlink(&x, &link).unwrap();
        let (moved, target) = (link.clone(), y.clone());
        *BEFORE_LOCK.lock().unwrap() = Some(Box::new(move || {
            std::fs::remove_file(&moved).unwrap();
            std::os::unix::fs::symlink(target, moved).unwrap();
        }));
        let node_id = built_from_data_dir(&link.join("w").display().to_string(), || {});
        let expected = built_from_data_dir(&control_y.join("w").display().to_string(), || {});
        assert_eq!(node_id, expected);
        assert!(holds_store(&y.join("w")));
        assert!(!holds_store(&x.join("w")));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_start_from_an_uninitialized_data_dir_leaves_it_untouched() {
        let dir = TempDataDir::new("uninitialized-start");
        let network_dir: &std::path::Path = dir.0.as_ref();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let start = || {
            runtime.block_on(Wallet::start_from_data_dir(
                &settings(),
                &dir.data_dir(),
                runtime.handle().clone(),
                unexpected_fail_stop,
            ))
        };
        let missing = |started: Result<Wallet, StartError>| {
            matches!(
                started,
                Err(StartError::Mnemonic(ReadMnemonicError::Missing { .. }))
            )
        };
        assert!(missing(start()));
        assert!(!network_dir.parent().unwrap().exists());
        std::fs::create_dir_all(network_dir).unwrap();
        assert!(missing(start()));
        assert_eq!(std::fs::read_dir(network_dir).unwrap().count(), 0);
    }

    /// A directory whose name is not UTF-8, and its sibling named as a lossy display shows it.
    fn invalid_and_lossy(root: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
        use std::os::unix::ffi::OsStrExt;

        let invalid = root.join(std::ffi::OsStr::from_bytes(b"\xff"));
        let lossy = root.join("\u{fffd}");
        std::fs::create_dir_all(&invalid).unwrap();
        std::fs::create_dir_all(&lossy).unwrap();
        (invalid, lossy)
    }

    #[test]
    fn a_relative_data_dir_under_a_working_directory_that_is_not_utf8_is_refused() {
        if !in_child(
            "tests::a_relative_data_dir_under_a_working_directory_that_is_not_utf8_is_refused",
        ) {
            return;
        }
        let root = child_root("cwd-not-utf8");
        let (invalid, lossy) = invalid_and_lossy(&root);
        std::env::set_current_dir(&invalid).unwrap();
        let started = start_moving("w", || {});
        assert!(
            matches!(&started, Err(StartError::Lock(LockError::NotUtf8 { path })) if *path == invalid.join("w").join("regtest")),
            "{:?}",
            started.err()
        );
        assert_eq!(std::fs::read_dir(&invalid).unwrap().count(), 0);
        assert_eq!(std::fs::read_dir(&lossy).unwrap().count(), 0);
        std::env::set_current_dir(&root).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_data_dir_through_a_link_to_a_directory_that_is_not_utf8_is_refused() {
        if !in_child("tests::a_data_dir_through_a_link_to_a_directory_that_is_not_utf8_is_refused")
        {
            return;
        }
        let root = child_root("link-not-utf8");
        let (invalid, lossy) = invalid_and_lossy(&root);
        let link = root.join("link");
        std::os::unix::fs::symlink(&invalid, &link).unwrap();
        let started = start_moving(&link.join("w").display().to_string(), || {});
        assert!(
            matches!(&started, Err(StartError::Lock(LockError::NotUtf8 { path })) if *path == invalid.join("w").join("regtest")),
            "{:?}",
            started.err()
        );
        assert_eq!(
            std::fs::read_dir(invalid.join("w").join("regtest"))
                .unwrap()
                .count(),
            0
        );
        assert_eq!(std::fs::read_dir(&lossy).unwrap().count(), 0);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_relative_data_dir_under_its_lossy_sibling_opens_there_alone() {
        if !in_child("tests::a_relative_data_dir_under_its_lossy_sibling_opens_there_alone") {
            return;
        }
        let root = child_root("cwd-lossy");
        let (invalid, lossy) = invalid_and_lossy(&root);
        std::env::set_current_dir(&lossy).unwrap();
        let started = start_moving("w", || {});
        assert!(refused_with_no_chain_source(&started));
        assert!(holds_store(&lossy.join("w")));
        assert_eq!(std::fs::read_dir(&invalid).unwrap().count(), 0);
        std::env::set_current_dir(&root).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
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
            // Nothing listens there.
            esplora_url: "http://127.0.0.1:1".parse().unwrap(),
            ..settings()
        };
        let created = Mnemonic::create(&dir.0).unwrap();
        let words: Vec<String> = created.words().map(String::from).collect();
        let seed = tender_ldk_engine::bip39::Mnemonic::parse(words.join(" "))
            .unwrap()
            .to_seed("");
        let hex = |bytes: &[u8]| -> Vec<u8> {
            bytes
                .iter()
                .flat_map(|byte| format!("{byte:02x}").into_bytes())
                .collect()
        };
        let master = tender_ldk_engine::bitcoin::bip32::Xpriv::new_master(
            tender_ldk_engine::bitcoin::Network::Regtest,
            &seed,
        )
        .unwrap();
        let keys_seed = master.private_key.secret_bytes();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            // No chain source answers, so the start fails once the build has written its files.
            let started = Wallet::start(
                &settings,
                &dir.data_dir(),
                created,
                runtime.handle().clone(),
                unexpected_fail_stop,
            )
            .await;
            assert!(refused_with_no_chain_source(&started));
        });
        // LDK Node's fail-stop thread drops the store after the start returns, and SQLite's
        // last close folds `-wal` into the database (fork `c7cb3aa` `src/lib.rs:3623-3660`).
        let sidecars = ["-wal", "-shm"].map(|suffix| {
            dir.0.file(&format!(
                "{}{suffix}",
                tender_ldk_engine::io::sqlite_store::SQLITE_DB_FILE_NAME
            ))
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while sidecars.iter().any(|path| path.exists()) {
            assert!(std::time::Instant::now() < deadline, "SQLite never closed");
            std::thread::sleep(Duration::from_millis(10));
        }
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
        let leaks: Vec<_> = files(dir.0.as_ref())
            .into_iter()
            .filter(|path| path != &dir.0.file(mnemonic::FILE))
            .filter(|path| {
                let bytes = std::fs::read(path).unwrap();
                secrets.iter().any(|secret| {
                    bytes
                        .windows(secret.len())
                        .any(|window| window == secret.as_slice())
                })
            })
            .collect();
        assert!(dir.0.file("ldk_node.log").exists(), "the node ran");
        assert_eq!(leaks, Vec::<std::path::PathBuf>::new());
    }

    /// Each key, by its namespaces, with the order it was created in and its value.
    type Entries = std::collections::BTreeMap<[String; 3], (usize, Vec<u8>)>;

    /// LDK Node's store in memory, and how many keys it has created; writes to the primary
    /// namespace in its second field fail once that many more have succeeded.
    #[derive(Default)]
    struct Memory(
        std::sync::Mutex<(usize, Entries)>,
        std::sync::Mutex<Option<((&'static str, &'static str), usize)>>,
    );

    impl Memory {
        fn keys(&self, primary: &str, secondary: &str) -> Vec<(usize, String)> {
            self.0
                .lock()
                .unwrap()
                .1
                .iter()
                .filter(|([p, s, _], _)| p == primary && s == secondary)
                .map(|([_, _, key], (created, _))| (*created, key.clone()))
                .collect()
        }
    }

    impl KVStoreSync for Memory {
        fn read(&self, primary: &str, secondary: &str, key: &str) -> io::Result<Vec<u8>> {
            self.0
                .lock()
                .unwrap()
                .1
                .get(&[primary.into(), secondary.into(), key.into()])
                .map(|(_, value)| value.clone())
                .ok_or_else(|| io::ErrorKind::NotFound.into())
        }

        fn write(
            &self,
            primary: &str,
            secondary: &str,
            key: &str,
            value: Vec<u8>,
        ) -> io::Result<()> {
            if let Some((failing, left)) = self.1.lock().unwrap().as_mut()
                && *failing == (primary, secondary)
            {
                if *left == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::Other,
                        "a write this test fails",
                    ));
                }
                *left -= 1;
            }
            let mut store = self.0.lock().unwrap();
            let (created, entries) = &mut *store;
            match entries.entry([primary.into(), secondary.into(), key.into()]) {
                Entry::Occupied(mut entry) => entry.get_mut().1 = value,
                Entry::Vacant(entry) => {
                    *created += 1;
                    entry.insert((*created, value));
                }
            }
            Ok(())
        }

        fn remove(&self, primary: &str, secondary: &str, key: &str, _lazy: bool) -> io::Result<()> {
            self.0
                .lock()
                .unwrap()
                .1
                .remove(&[primary.into(), secondary.into(), key.into()]);
            Ok(())
        }

        fn list(&self, primary: &str, secondary: &str) -> io::Result<Vec<String>> {
            Ok(self
                .keys(primary, secondary)
                .into_iter()
                .map(|(_, key)| key)
                .collect())
        }
    }

    impl PaginatedKVStoreSync for Memory {
        /// Every key in one page, newest first.
        fn list_paginated(
            &self,
            primary: &str,
            secondary: &str,
            _page_token: Option<PageToken>,
        ) -> io::Result<PaginatedListResponse> {
            let mut keys = self.keys(primary, secondary);
            keys.sort_unstable_by_key(|(created, _)| std::cmp::Reverse(*created));
            Ok(PaginatedListResponse {
                keys: keys.into_iter().map(|(_, key)| key).collect(),
                next_page_token: None,
            })
        }
    }

    impl BatchKVStoreSync for Memory {
        fn write_batch(&self, ops: Vec<BatchOp>) -> io::Result<()> {
            if ops.len() > MAX_BATCH_OPS {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "batch exceeds MAX_BATCH_OPS",
                ));
            }
            let mut seen = std::collections::HashSet::with_capacity(ops.len());
            for op in &ops {
                if !seen.insert(op.key_parts()) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "duplicate key in write_batch",
                    ));
                }
            }
            if ops.is_empty() {
                return Ok(());
            }
            {
                let mut limit = self.1.lock().unwrap();
                if let Some((failing, left)) = limit.as_mut() {
                    let matching = ops
                        .iter()
                        .filter(|op| {
                            matches!(
                                op,
                                BatchOp::Put {
                                    primary_namespace,
                                    secondary_namespace,
                                    ..
                                } if *failing == (&**primary_namespace, &**secondary_namespace)
                            )
                        })
                        .count();
                    if matching > 0 {
                        if *left < matching {
                            *left = 0;
                            return Err(io::Error::new(
                                io::ErrorKind::Other,
                                "a write this test fails",
                            ));
                        }
                        *left -= matching;
                    }
                }
            }
            let mut store = self.0.lock().unwrap();
            let (created, entries) = &mut *store;
            for op in ops {
                match op {
                    BatchOp::Put {
                        primary_namespace,
                        secondary_namespace,
                        key,
                        buf,
                    } => match entries.entry([primary_namespace, secondary_namespace, key]) {
                        Entry::Occupied(mut entry) => entry.get_mut().1 = buf,
                        Entry::Vacant(entry) => {
                            *created += 1;
                            entry.insert((*created, buf));
                        }
                    },
                    BatchOp::Remove {
                        primary_namespace,
                        secondary_namespace,
                        key,
                    } => {
                        entries.remove(&[primary_namespace, secondary_namespace, key]);
                    }
                }
            }
            Ok(())
        }
    }

    #[test]
    fn a_start_with_a_hosts_store_refuses_default_file_log_sink_without_touching_store() {
        let settings = Settings {
            log: LogSink::default(),
            ..settings()
        };
        let memory = Arc::new(Memory::default());
        let runtime = tokio::runtime::Builder::new_multi_thread().build().unwrap();
        let started = runtime.block_on(Wallet::start_with_store(
            &settings,
            vector(),
            PaginatedKVStoreSyncWrapper(Arc::clone(&memory)),
            runtime.handle().clone(),
            unexpected_fail_stop,
        ));
        assert!(matches!(started, Err(StartError::DefaultLogSinkWithStore)));
        assert_eq!(
            memory.list(kv::PRIMARY, kv::META_SECONDARY).unwrap(),
            Vec::<String>::new()
        );
    }

    #[test]
    fn a_start_with_a_hosts_store_accepts_an_explicit_log_file_path_with_no_data_dir() {
        let log_dir = TempDataDir::new("host-store-log-file");
        std::fs::create_dir_all(log_dir.0.as_ref()).unwrap();
        let custom_log = log_dir.0.file("custom.log");
        let settings = Settings {
            esplora_url: "http://127.0.0.1:1".parse().unwrap(),
            log: LogSink::File {
                path: Some(custom_log.display().to_string().parse().unwrap()),
                max_level: Some(LogLevel::Info),
            },
            ..settings()
        };
        let memory = Arc::new(Memory::default());
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let started = runtime.block_on(Wallet::start_with_store(
            &settings,
            vector(),
            PaginatedKVStoreSyncWrapper(Arc::clone(&memory)),
            runtime.handle().clone(),
            unexpected_fail_stop,
        ));
        assert!(refused_with_no_chain_source(&started));
        assert!(custom_log.exists());
    }

    #[test]
    fn a_start_with_a_hosts_store_keeps_the_nodes_state_in_it_with_no_data_dir() {
        let settings = Settings {
            // Nothing listens there.
            esplora_url: "http://127.0.0.1:1".parse().unwrap(),
            log: LogSink::Facade,
            ..settings()
        };
        let memory = Arc::new(Memory::default());
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            // No chain source answers, so the start fails once the build has written its state.
            let started = Wallet::start_with_store(
                &settings,
                vector(),
                PaginatedKVStoreSyncWrapper(Arc::clone(&memory)),
                runtime.handle().clone(),
                unexpected_fail_stop,
            )
            .await;
            assert!(refused_with_no_chain_source(&started));
        });
        // LDK Node's key for the BDK wallet's descriptor (`src/io/mod.rs:77-79` at `c3eb0b6`).
        assert!(memory.read("bdk_wallet", "", "descriptor").is_ok());
        assert_eq!(
            kv::SchemaVersion::decode(
                &memory
                    .read(kv::PRIMARY, kv::META_SECONDARY, kv::SCHEMA_VERSION_KEY)
                    .unwrap()
            ),
            Ok(kv::SchemaVersion {
                version: kv::SCHEMA_VERSION,
                network: Network::Regtest,
            })
        );
    }

    /// Minimal in-process regtest Esplora stub serving genesis only so `Node::start` completes.
    pub(crate) struct StubEsplora {
        addr: std::net::SocketAddr,
        stop: Arc<std::sync::atomic::AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    struct GenesisChain {
        hash: String,
        header_hex: String,
        blocks: String,
        fee_estimates: String,
        block_status: String,
    }

    fn serve_esplora(
        stream: std::net::TcpStream,
        chain: &GenesisChain,
        stop: &std::sync::atomic::AtomicBool,
    ) {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::sync::atomic::Ordering;

        let Ok(mut writer) = stream.try_clone() else {
            return;
        };
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        while !stop.load(Ordering::Relaxed) {
            line.clear();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                break;
            }
            let mut parts = line.split_whitespace();
            let method = parts.next().unwrap_or_default().to_string();
            let path = parts.next().unwrap_or_default().to_string();
            let mut content_length = 0;
            loop {
                line.clear();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    return;
                }
                let hdr = line.trim_end();
                if hdr.is_empty() {
                    break;
                }
                if let Some((name, value)) = hdr.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    content_length = value.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0; content_length];
            if reader.read_exact(&mut body).is_err() {
                break;
            }
            let block = path
                .strip_prefix("/block/")
                .and_then(|rest| rest.split_once('/'));
            let (status, reply) = match (method.as_str(), path.as_str(), block) {
                ("GET", "/blocks", _) => (200, chain.blocks.as_str()),
                ("GET", "/blocks/tip/hash" | "/block-height/0", _) => (200, chain.hash.as_str()),
                ("GET", "/blocks/tip/height", _) => (200, "0"),
                ("GET", "/fee-estimates", _) => (200, chain.fee_estimates.as_str()),
                ("GET", _, Some((h, "header"))) if h == chain.hash => {
                    (200, chain.header_hex.as_str())
                }
                ("GET", _, Some((h, "status"))) if h == chain.hash => {
                    (200, chain.block_status.as_str())
                }
                ("GET", _, _) if path.starts_with("/scripthash/") => (200, "[]"),
                ("POST", "/txs/package", _) => {
                    (200, r#"{"package_msg":"success","tx-results":{}}"#)
                }
                _ => (404, "not found"),
            };
            let response = format!(
                "HTTP/1.1 {status} {}\r\nContent-Length: {}\r\n\r\n{reply}",
                if status == 200 { "OK" } else { "Not Found" },
                reply.len()
            );
            if writer.write_all(response.as_bytes()).is_err() || writer.flush().is_err() {
                break;
            }
        }
    }

    impl StubEsplora {
        pub(crate) fn start() -> Self {
            Self::start_with(
                r#"{"1":1.0,"144":1.0}"#.to_string(),
                r#"{"in_best_chain":true,"height":0,"next_best":null}"#.to_string(),
            )
        }

        fn start_with(fee_estimates: String, block_status: String) -> Self {
            use std::fmt::Write as _;
            use std::net::TcpListener;
            use std::sync::atomic::{AtomicBool, Ordering};

            use tender_ldk_engine::bitcoin::consensus::encode::serialize;
            use tender_ldk_engine::bitcoin::constants::genesis_block;

            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let flag = Arc::clone(&stop);
            let genesis = genesis_block(bitcoin::Network::Regtest);
            let header = genesis.header;
            let hash = genesis.block_hash().to_string();
            let header_hex = serialize(&header).iter().fold(String::new(), |mut out, b| {
                let _ = write!(out, "{b:02x}");
                out
            });
            let blocks = format!(
                r#"[{{"id":"{hash}","height":0,"version":{},"timestamp":{},"tx_count":{},"size":{},"weight":{},"merkle_root":"{}","previousblockhash":null,"mediantime":{},"nonce":{},"bits":{},"difficulty":0.0}}]"#,
                header.version.to_consensus(),
                header.time,
                genesis.txdata.len(),
                serialize(&genesis).len(),
                genesis.weight().to_wu(),
                header.merkle_root,
                header.time,
                header.nonce,
                header.bits.to_consensus(),
            );
            let chain = Arc::new(GenesisChain {
                hash,
                header_hex,
                blocks,
                fee_estimates,
                block_status,
            });
            let thread = std::thread::spawn(move || {
                for stream in listener.incoming() {
                    if flag.load(Ordering::Relaxed) {
                        break;
                    }
                    let Ok(stream) = stream else { continue };
                    let chain = Arc::clone(&chain);
                    let stop = Arc::clone(&flag);
                    std::thread::spawn(move || serve_esplora(stream, &chain, &stop));
                }
            });
            Self {
                addr,
                stop,
                thread: Some(thread),
            }
        }

        pub(crate) fn url(&self) -> String {
            format!("http://{}", self.addr)
        }
    }

    impl Drop for StubEsplora {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
            let _ = std::net::TcpStream::connect(self.addr);
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
        }
    }

    #[test]
    fn a_start_with_a_hosts_store_starts_and_stops_with_no_data_dir() {
        let esplora = StubEsplora::start();
        let settings = Settings {
            esplora_url: esplora.url().parse().unwrap(),
            log: LogSink::Facade,
            rgs_url: "http://127.0.0.1:1".parse().unwrap(),
            ..settings()
        };
        let memory = Arc::new(Memory::default());
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let handle = runtime.handle().clone();
        runtime.block_on(async move {
            let wallet = Wallet::start_with_store(
                &settings,
                vector(),
                PaginatedKVStoreSyncWrapper(Arc::clone(&memory)),
                handle,
                unexpected_fail_stop,
            )
            .await
            .unwrap();
            assert!(wallet.status().await.unwrap().running);
            wallet.stop().await.unwrap();
        });
    }

    #[test]
    fn a_fail_stopped_node_refuses_a_send_before_its_cached_record_answers() {
        use tender_ldk_engine::bitcoin::secp256k1::{Secp256k1, SecretKey};
        use tender_ldk_engine::lightning_invoice::InvoiceBuilder;
        use tender_ldk_engine::lightning_types::payment::PaymentSecret;

        let esplora = StubEsplora::start();
        let settings = Settings {
            esplora_url: esplora.url().parse().unwrap(),
            log: LogSink::Facade,
            rgs_url: "http://127.0.0.1:1".parse().unwrap(),
            ..settings()
        };
        let memory = Arc::new(Memory::default());
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let secp = Secp256k1::new();
        let key = SecretKey::from_slice(&[0x42; 32]).unwrap();
        let invoice = InvoiceBuilder::new(Currency::Regtest)
            .description("coffee".to_string())
            .payment_hash(PaymentHash([9; 32]))
            .payment_secret(PaymentSecret([8; 32]))
            .duration_since_epoch(now)
            .min_final_cltv_expiry_delta(144)
            .amount_milli_satoshis(1_000_000)
            .build_signed(|digest| secp.sign_ecdsa_recoverable(digest, &key))
            .unwrap();
        let payable = tender_core::scan::scan(&invoice.to_string(), Network::Regtest, now).unwrap();
        let stops = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&stops);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let handle = runtime.handle().clone();
        runtime.block_on(async move {
            let wallet = Wallet::start_with_store(
                &settings,
                vector(),
                PaginatedKVStoreSyncWrapper(Arc::clone(&memory)),
                handle,
                move |stop: &FailStop| recorded.lock().unwrap().push(stop.clone()),
            )
            .await
            .unwrap();
            // The send's reservation is the one write it lets through: with no channel, LDK
            // finds no route, and its rollback's write fails.
            *memory.1.lock().unwrap() = Some(((kv::PRIMARY, kv::PAYMENTS_SECONDARY), 1));
            let sent = wallet
                .blocking(move |node| node.bolt11_payment().send(&invoice, None))
                .await
                .unwrap();
            assert!(matches!(sent, Err(NodeError::PersistenceFailed)), "{sent:?}");
            let operations: Vec<_> = stops.lock().unwrap().iter().map(|stop| stop.operation).collect();
            assert_eq!(operations, [tender_ldk_engine::FailStopOperation::RollbackWrite]);
            // The record is still Pending, which would answer `Duplicate` without the check.
            let refused = wallet.send(payable, None, None).await;
            assert!(
                matches!(&refused, Err(PayError::FailStopped { stop, .. }) if stop.operation == tender_ldk_engine::FailStopOperation::RollbackWrite),
                "{refused:?}"
            );
            let stuck = wallet
                .detached
                .spawn_tracked(&wallet.runtime, std::future::pending::<()>());
            let stopped = tokio::time::timeout(DETACHED_STOP_WAIT / 2, wallet.stop())
                .await
                .expect("waited for a write task");
            stuck.abort();
            assert!(
                matches!(
                    stopped,
                    Err(StopError::Node {
                        quiescent: true,
                        source: NodeError::NotRunning,
                        unhandled: None,
                    })
                ),
                "{stopped:?}"
            );
        });
    }

    #[test]
    fn a_mid_drain_fail_stop_skips_remaining_detached_wait() {
        use tender_ldk_engine::bitcoin::secp256k1::{Secp256k1, SecretKey};
        use tender_ldk_engine::lightning_invoice::InvoiceBuilder;
        use tender_ldk_engine::lightning_types::payment::PaymentSecret;

        let esplora = StubEsplora::start();
        let settings = offline(&esplora);
        let memory = Arc::new(Memory::default());
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let secp = Secp256k1::new();
        let key = SecretKey::from_slice(&[0x44; 32]).unwrap();
        let hash = PaymentHash([14; 32]);
        let invoice = InvoiceBuilder::new(Currency::Regtest)
            .description("mid-drain".to_string())
            .payment_hash(hash)
            .payment_secret(PaymentSecret([15; 32]))
            .duration_since_epoch(now)
            .min_final_cltv_expiry_delta(144)
            .amount_milli_satoshis(1_000_000)
            .build_signed(|digest| secp.sign_ecdsa_recoverable(digest, &key))
            .unwrap();
        let payment_id = PaymentId(hash.0);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let handle = runtime.handle().clone();
        runtime.block_on(async move {
            let wallet = Wallet::start_with_store(
                &settings,
                vector(),
                PaginatedKVStoreSyncWrapper(Arc::clone(&memory)),
                handle.clone(),
                |_: &FailStop| {},
            )
            .await
            .unwrap();
            let sent = wallet
                .blocking(move |node| node.bolt11_payment().send(&invoice, None))
                .await
                .unwrap();
            assert!(matches!(sent, Err(NodeError::RouteNotFound)), "{sent:?}");

            let stuck = wallet
                .detached
                .spawn_tracked(&wallet.runtime, std::future::pending::<()>());
            let node = Arc::clone(&wallet.node);
            let fail_memory = Arc::clone(&memory);
            let trip_runtime = handle.clone();
            drop(wallet.detached.spawn_tracked(&wallet.runtime, async move {
                while node.status().is_running || !node.quiescent_for_lease_release() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                *fail_memory.1.lock().unwrap() = Some((("outbound_tombstones", ""), 0));
                let removed = trip_runtime
                    .spawn_blocking(move || node.remove_payment(&payment_id))
                    .await
                    .unwrap();
                assert_eq!(removed, Err(NodeError::PersistenceFailed));
            }));

            let stopped = tokio::time::timeout(DETACHED_STOP_WAIT / 2, wallet.stop())
                .await
                .expect("mid-drain fail-stop waited for the stalled detached task");
            stuck.abort();
            assert!(
                matches!(
                    stopped,
                    Err(StopError::Node {
                        quiescent: true,
                        source: NodeError::NotRunning,
                        unhandled: None,
                    })
                ),
                "{stopped:?}"
            );
        });
    }

    #[test]
    fn a_wallet_with_no_channel_prepares_no_send_of_everything_and_asks_no_service() {
        let esplora = StubEsplora::start();
        let memory = Arc::new(Memory::default());
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let wallet = runtime
            .block_on(Wallet::start_with_store(
                &offline(&esplora),
                vector(),
                PaginatedKVStoreSyncWrapper(memory),
                runtime.handle().clone(),
                unexpected_fail_stop,
            ))
            .unwrap();
        // The caller may be on another runtime, which has no timer.
        let elsewhere = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        elsewhere.block_on(async {
            // Nothing listens on port 1, so a request would fail as `Lnurl`.
            let target: LnurlTarget = "shop@127.0.0.1:1".parse().unwrap();
            let refused = wallet.prepare_lnurl_send_all(&target, None).await;
            assert!(
                matches!(refused, Err(LnurlSendError::NoUsableChannel)),
                "{refused:?}"
            );
            let unreached = wallet.resolve_lnurl(&target).await;
            assert!(
                matches!(unreached, Err(LnurlError::Http { .. })),
                "{unreached:?}"
            );
        });
        runtime.block_on(wallet.stop()).unwrap();
    }

    #[test]
    fn a_wallet_with_no_channel_refuses_a_send_on_chain_and_records_none() {
        let esplora = StubEsplora::start();
        let memory = Arc::new(Memory::default());
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let wallet = runtime
            .block_on(Wallet::start_with_store(
                &offline(&esplora),
                vector(),
                PaginatedKVStoreSyncWrapper(memory),
                runtime.handle().clone(),
                unexpected_fail_stop,
            ))
            .unwrap();
        // The caller may be on another runtime, which has no timer.
        let elsewhere = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        elsewhere.block_on(async {
            let id = OnchainSendId([7; 32]);
            let amount = OnchainAmount::Exact(Msat(50_000_000).try_into().unwrap());
            let send = |to: &str| {
                let fee = FeeSelection::default();
                wallet.send_onchain(id, to.parse().unwrap(), amount, fee, DuplicateSend::Refuse)
            };
            let refused = send("bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080").await;
            let refused = refused.unwrap_err();
            assert!(
                matches!(
                    refused.reason(),
                    OnchainSendReason::Refused(tender_core::onchain_send::Refused::OverMaximum {
                        max: Sat(0),
                        ..
                    })
                ),
                "{refused:?}"
            );
            let refused = send("tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx")
                .await
                .unwrap_err();
            assert!(
                matches!(refused.reason(), OnchainSendReason::OtherNetwork { .. }),
                "{refused:?}"
            );
            assert_eq!(refused.kind(), ErrorKind::Rule);
            assert_eq!(wallet.onchain_payment(id).await.unwrap(), None);
        });
        runtime.block_on(wallet.stop()).unwrap();
    }

    #[test]
    fn a_clean_stop_releases_wallet_lock_and_allows_restart() {
        let esplora = StubEsplora::start();
        let dir = TempDataDir::new("clean-stop-restart");
        let settings = Settings {
            esplora_url: esplora.url().parse().unwrap(),
            rgs_url: "http://127.0.0.1:1".parse().unwrap(),
            ..settings()
        };
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let handle = runtime.handle().clone();
        let data_dir = dir.data_dir();
        runtime.block_on(async {
            let wallet = Wallet::start(
                &settings,
                &data_dir,
                vector(),
                handle.clone(),
                unexpected_fail_stop,
            )
            .await
            .unwrap();
            assert!(wallet.status().await.unwrap().running);
            assert!(matches!(lock::locked(&dir.0), Err(LockError::InUse { .. })));
            wallet.stop().await.unwrap();

            assert!(lock::locked(&dir.0).is_ok());

            let restarted =
                Wallet::start(&settings, &data_dir, vector(), handle, unexpected_fail_stop)
                    .await
                    .unwrap();
            assert!(restarted.status().await.unwrap().running);
            restarted.stop().await.unwrap();
        });
        assert!(lock::locked(&dir.0).is_ok());
    }

    #[test]
    fn an_unquiescent_stop_keeps_wallet_lock_held_until_store_drops() {
        let esplora = StubEsplora::start();
        let dir = TempDataDir::new("unquiescent-lock-held");
        let settings = Settings {
            esplora_url: esplora.url().parse().unwrap(),
            rgs_url: "http://127.0.0.1:1".parse().unwrap(),
            ..settings()
        };
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let handle = runtime.handle().clone();
        let data_dir = dir.data_dir();
        runtime.block_on(async {
            let wallet = Wallet::start(
                &settings,
                &data_dir,
                vector(),
                handle.clone(),
                unexpected_fail_stop,
            )
            .await
            .unwrap();
            let held_store = wallet.kv.clone();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
            let task = wallet.detached.spawn_tracked(&handle, async move {
                let _store = held_store;
                let _ = release_rx.await;
            });

            let err = wallet.stop().await.unwrap_err();
            assert!(!err.is_quiescent(), "expected unquiescent stop: {err:?}");
            assert!(
                matches!(err, StopError::DetachedTasksTimedOut { remaining: 1, .. }),
                "{err:?}"
            );
            assert!(matches!(lock::locked(&dir.0), Err(LockError::InUse { .. })));

            let _ = release_tx.send(());
            task.await.unwrap();
        });
        assert!(lock::locked(&dir.0).is_ok());
    }

    #[test]
    fn a_gated_faulty_store_op_holds_wallet_lock_through_fail_stop_until_dropped() {
        use std::num::NonZeroUsize;
        use std::path::PathBuf;
        use tender_ldk_engine::lightning::util::persist::KVStore;

        let esplora = StubEsplora::start();
        let dir = TempDataDir::new("gated-faulty-lock");
        let gate_dir = TempDataDir::new("gated-faulty-gates");
        std::fs::create_dir_all(&gate_dir.0).unwrap();
        let lock::Locked {
            dir: locked_dir,
            file: lock,
        } = lock::locked(&dir.0).unwrap();
        let sqlite = LockedStore {
            store: open_sqlite_store(&locked_dir).unwrap(),
            _lock: lock,
        };
        let rules = vec![
            faults::Rule {
                op: faults::Op::Write,
                primary: "tender".to_string(),
                secondary: "test".to_string(),
                key: Some("gated".to_string()),
                nth: NonZeroUsize::new(1).unwrap(),
                action: faults::Action::Gate("hold".to_string()),
            },
            faults::Rule {
                op: faults::Op::Write,
                primary: kv::PRIMARY.to_string(),
                secondary: kv::PAYMENTS_SECONDARY.to_string(),
                key: None,
                nth: NonZeroUsize::new(2).unwrap(),
                action: faults::Action::Fail,
            },
        ];
        let faulty =
            faults::FaultyStore::new(sqlite, rules, Some(PathBuf::from(gate_dir.0.as_ref())))
                .unwrap();
        // Start the gated op before moving `faulty` into the wallet, so only this future holds
        // `Arc<LockedStore<SqliteStore>>` after the wallet stops and drops.
        let gated_write = KVStore::write(&faulty, "tender", "test", "gated", vec![1]);
        assert!(gate_dir.0.file("hold.parked").exists());

        let settings = offline(&esplora);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let handle = runtime.handle().clone();
        let invoice = amountless(PaymentHash([0x55; 32]));
        runtime.block_on(async {
            let wallet =
                Wallet::start_with_store(&settings, vector(), faulty, handle, |_: &FailStop| {})
                    .await
                    .unwrap();

            let sent = wallet
                .blocking(move |node| {
                    node.bolt11_payment()
                        .send_using_amount(&invoice, 1_000, None)
                })
                .await
                .unwrap();
            assert!(sent.is_err());

            let stop_err = wallet.stop().await.unwrap_err();
            assert!(
                matches!(
                    stop_err,
                    StopError::Node {
                        source: NodeError::NotRunning,
                        ..
                    }
                ),
                "{stop_err:?}"
            );
            // The parked FaultyStore op still holds Arc<LockedStore<SqliteStore>>.
            assert!(matches!(lock::locked(&dir.0), Err(LockError::InUse { .. })));

            std::fs::write(gate_dir.0.file("hold.release"), b"error").unwrap();
            let gated_err = gated_write.await.unwrap_err();
            assert!(
                gated_err.to_string().contains("injected fault"),
                "{gated_err}"
            );
        });
        assert!(lock::locked(&dir.0).is_ok());
    }

    /// A regtest invoice for `payment_hash` that names no amount.
    fn amountless(
        payment_hash: PaymentHash,
    ) -> tender_ldk_engine::lightning_invoice::Bolt11Invoice {
        use tender_ldk_engine::bitcoin::secp256k1::{Secp256k1, SecretKey};
        use tender_ldk_engine::lightning_invoice::InvoiceBuilder;
        use tender_ldk_engine::lightning_types::payment::PaymentSecret;

        let secp = Secp256k1::new();
        let key = SecretKey::from_slice(&[0x42; 32]).unwrap();
        InvoiceBuilder::new(Currency::Regtest)
            .description("coffee".to_string())
            .payment_hash(payment_hash)
            .payment_secret(PaymentSecret([8; 32]))
            .current_timestamp()
            .min_final_cltv_expiry_delta(144)
            .build_signed(|digest| secp.sign_ecdsa_recoverable(digest, &key))
            .unwrap()
    }

    /// Settings for a start on a host's store that no peer or RGS server answers.
    fn offline(esplora: &StubEsplora) -> Settings {
        Settings {
            esplora_url: esplora.url().parse().unwrap(),
            log: LogSink::Facade,
            rgs_url: "http://127.0.0.1:1".parse().unwrap(),
            ..settings()
        }
    }

    /// Waits until nothing but the test holds `memory`, so no earlier node writes to it again.
    fn released(memory: &Arc<Memory>) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while Arc::strong_count(memory) > 1 {
            assert!(
                std::time::Instant::now() < deadline,
                "the node kept its store"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "one send, its repair and its retry, in order"
    )]
    fn a_send_the_build_releases_has_no_reason_and_its_retry_reads_from_one_record() {
        use tender_ldk_engine::payment::{FailureProvenance, PaymentStatus};

        if !in_child(
            "tests::a_send_the_build_releases_has_no_reason_and_its_retry_reads_from_one_record",
        ) {
            return;
        }
        let esplora = StubEsplora::start();
        let settings = offline(&esplora);
        let hash = PaymentHash([9; 32]);
        let invoice = amountless(hash);
        let payment_id = tender_ldk_engine::lightning::ln::channelmanager::PaymentId(hash.0);
        let memory = Arc::new(Memory::default());
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let start = |store: &Arc<Memory>| {
            runtime.block_on(Wallet::start_with_store(
                &settings,
                vector(),
                PaginatedKVStoreSyncWrapper(Arc::clone(store)),
                runtime.handle().clone(),
                |_: &FailStop| {},
            ))
        };

        // The rollback's write fails, so the node fail-stops with attempt 0 reserved.
        let wallet = start(&memory).unwrap();
        *memory.1.lock().unwrap() = Some(((kv::PRIMARY, kv::PAYMENTS_SECONDARY), 1));
        let first = invoice.clone();
        let sent = runtime
            .block_on(wallet.blocking(move |node| {
                node.bolt11_payment()
                    .send_using_amount(&first, 1_000_000, None)
            }))
            .unwrap();
        assert!(
            matches!(sent, Err(NodeError::PersistenceFailed)),
            "{sent:?}"
        );
        let _ = runtime.block_on(wallet.stop());
        released(&memory);
        *memory.1.lock().unwrap() = None;
        assert_eq!(memory.keys("outbound_reservations", "").len(), 1);

        let repaired = Arc::new(std::sync::Mutex::new(None));
        let seen = Arc::clone(&repaired);
        let raw = Arc::clone(&memory);
        *AFTER_START.lock().unwrap() = Some(Box::new(move |node: &Node| {
            let record = node.payment_record(&payment_id).unwrap().unwrap();
            *seen.lock().unwrap() = Some((
                record.details.status,
                record.failure,
                raw.keys("outbound_reservations", "").len(),
            ));
        }));
        let wallet = start(&memory).unwrap();
        assert_eq!(
            *repaired.lock().unwrap(),
            Some((
                PaymentStatus::Failed,
                Some(FailureProvenance::Recorded(None)),
                0
            ))
        );
        let sends_key = kv::payment_hash_key(hash);
        assert!(
            memory
                .read(kv::PRIMARY, kv::SENDS_SECONDARY, &sends_key)
                .is_err()
        );
        // A row this node's record makes stale is never read.
        memory
            .write(
                kv::PRIMARY,
                kv::SENDS_SECONDARY,
                &sends_key,
                kv::encode_send_failure(Reason::from_ldk(Some(
                    PaymentFailureReason::PaymentExpired,
                ))),
            )
            .unwrap();
        let failed = |amount, reason| {
            Some(Payment {
                payment_hash: hash,
                amount: Some(Msat(amount)),
                state: SendState::Failed {
                    reason: Some(Reason::from_ldk(reason)),
                },
            })
        };
        assert_eq!(
            runtime.block_on(wallet.payment(hash)).unwrap(),
            failed(1_000_000, None)
        );

        // With no channel LDK finds no route, and the rollback records why with attempt 1.
        let mut events = wallet.subscribe();
        let retry = invoice.clone();
        let sent = runtime
            .block_on(wallet.blocking(move |node| {
                node.bolt11_payment()
                    .send_using_amount(&retry, 2_000_000, None)
            }))
            .unwrap();
        assert!(matches!(sent, Err(NodeError::RouteNotFound)), "{sent:?}");
        let next = runtime
            .block_on(async { tokio::time::timeout(Duration::from_secs(10), events.next()).await });
        assert!(
            matches!(next, Ok(Next::Event(WalletEvent::PaymentFailed { payment_hash, .. })) if payment_hash == hash),
            "{next:?}"
        );
        assert_eq!(
            runtime.block_on(wallet.payment(hash)).unwrap(),
            failed(2_000_000, Some(PaymentFailureReason::RouteNotFound))
        );
        assert_eq!(
            memory
                .read(kv::PRIMARY, kv::SENDS_SECONDARY, &sends_key)
                .unwrap(),
            kv::encode_send_failure(Reason::from_ldk(Some(PaymentFailureReason::PaymentExpired)))
        );
        runtime.block_on(wallet.stop()).unwrap();
    }

    #[test]
    fn a_send_older_code_failed_keeps_its_reason_through_the_migration() {
        use tender_ldk_engine::lightning::ln::channelmanager::PaymentId;
        use tender_ldk_engine::lightning::util::ser::Writeable;
        use tender_ldk_engine::payment::{
            FailureProvenance, PaymentDetails, PaymentKind, PaymentStatus,
        };

        let esplora = StubEsplora::start();
        let settings = offline(&esplora);
        let hash = PaymentHash([7; 32]);
        let payment_id = PaymentId(hash.0);
        let memory = Arc::new(Memory::default());
        memory
            .write(
                kv::PRIMARY,
                kv::META_SECONDARY,
                kv::SCHEMA_VERSION_KEY,
                kv::SchemaVersion {
                    version: 6,
                    network: Network::Regtest,
                }
                .encode(),
            )
            .unwrap();
        // `PaymentDetails` encodes no attempt, as LDK Node wrote a record before it had one.
        let older = PaymentDetails {
            id: payment_id,
            kind: PaymentKind::Bolt11 {
                hash,
                preimage: None,
                secret: None,
                counterparty_skimmed_fee_msat: None,
            },
            amount_msat: Some(1_000_000),
            fee_paid_msat: None,
            direction: tender_ldk_engine::payment::PaymentDirection::Outbound,
            status: PaymentStatus::Failed,
            latest_update_timestamp: 0,
        };
        memory
            .write("payments", "", &hash.to_string(), older.encode())
            .unwrap();
        let route = Reason::from_ldk(Some(PaymentFailureReason::RouteNotFound));
        memory
            .write(
                kv::PRIMARY,
                kv::SENDS_SECONDARY,
                &kv::payment_hash_key(hash),
                kv::encode_send_failure(route),
            )
            .unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let wallet = runtime
            .block_on(Wallet::start_with_store(
                &settings,
                vector(),
                PaginatedKVStoreSyncWrapper(Arc::clone(&memory)),
                runtime.handle().clone(),
                unexpected_fail_stop,
            ))
            .unwrap();
        let record = runtime
            .block_on(wallet.blocking(move |node| node.payment_record(&payment_id)))
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            record.failure,
            Some(FailureProvenance::Recorded(Some(
                PaymentFailureReason::RouteNotFound
            )))
        );
        assert_eq!(
            runtime.block_on(wallet.payment(hash)).unwrap(),
            Some(Payment {
                payment_hash: hash,
                amount: Some(Msat(1_000_000)),
                state: SendState::Failed {
                    reason: Some(route)
                },
            })
        );
        runtime.block_on(wallet.stop()).unwrap();
        assert_eq!(memory.list("payments", "").unwrap(), [""; 0]);
        assert_eq!(
            memory.list(kv::PRIMARY, kv::SENDS_SECONDARY).unwrap(),
            [""; 0]
        );
    }

    #[test]
    fn an_invoice_paid_under_an_event_id_before_the_migration_is_still_our_own() {
        use tender_ldk_engine::bitcoin::secp256k1::{Secp256k1, SecretKey};
        use tender_ldk_engine::lightning::ln::channelmanager::PaymentId;
        use tender_ldk_engine::lightning::util::ser::Writeable;
        use tender_ldk_engine::lightning_invoice::InvoiceBuilder;
        use tender_ldk_engine::lightning_types::payment::PaymentSecret;
        use tender_ldk_engine::payment::{
            PaymentDetails, PaymentDirection, PaymentKind, PaymentStatus,
        };

        let esplora = StubEsplora::start();
        let settings = offline(&esplora);
        let hash = PaymentHash([8; 32]);
        let payment_id = PaymentId([9; 32]);
        let invoice = InvoiceBuilder::new(Currency::Regtest)
            .description("ours".to_string())
            .payment_hash(hash)
            .payment_secret(PaymentSecret([10; 32]))
            .duration_since_epoch(SystemTime::now().duration_since(UNIX_EPOCH).unwrap())
            .min_final_cltv_expiry_delta(144)
            .amount_milli_satoshis(1_000_000)
            .build_signed(|digest| {
                let key = SecretKey::from_slice(&[0x45; 32]).unwrap();
                Secp256k1::new().sign_ecdsa_recoverable(digest, &key)
            })
            .unwrap();
        let received = PaymentDetails {
            id: payment_id,
            kind: PaymentKind::Bolt11 {
                hash,
                preimage: None,
                secret: None,
                counterparty_skimmed_fee_msat: None,
            },
            amount_msat: Some(1_000_000),
            fee_paid_msat: None,
            direction: PaymentDirection::Inbound,
            status: PaymentStatus::Succeeded,
            latest_update_timestamp: 0,
        };
        let memory = Arc::new(Memory::default());
        let schema = kv::SchemaVersion {
            version: 6,
            network: Network::Regtest,
        };
        for (primary, secondary, key, buf) in [
            (
                kv::PRIMARY,
                kv::META_SECONDARY,
                kv::SCHEMA_VERSION_KEY,
                schema.encode(),
            ),
            (
                "payments",
                "",
                &*kv::payment_hash_key(PaymentHash(payment_id.0)),
                received.encode(),
            ),
        ] {
            memory.write(primary, secondary, key, buf).unwrap();
        }
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let wallet = Wallet::start_with_store(
                &settings,
                vector(),
                PaginatedKVStoreSyncWrapper(memory),
                runtime.handle().clone(),
                unexpected_fail_stop,
            )
            .await
            .unwrap();
            let payable = wallet.parse_invoice(invoice.to_string()).await.unwrap();
            let preflight = wallet.preflight_send(&payable, None, None).await;
            assert!(
                matches!(preflight, Err(PayError::OwnInvoice { payment_hash }) if payment_hash == hash),
                "{preflight:?}"
            );
            let sent = wallet.send(payable, None, None).await;
            assert!(
                matches!(sent, Err(PayError::OwnInvoice { payment_hash }) if payment_hash == hash),
                "{sent:?}"
            );
            wallet.stop().await.unwrap();
        });
    }

    /// How long the test below waits on the loop, and the loop on it.
    const HOLD: Duration = Duration::from_secs(30);

    /// A store whose read of a payment record signals `entered`, waits up to 30 s for `release`,
    /// then returns corrupt bytes so `expire_slot` hits a permanent `CorruptPaymentRecord` error.
    struct HeldCorruptPaymentRead {
        memory: Arc<Memory>,
        target_key: String,
        entered: std::sync::mpsc::Sender<()>,
        release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl KVStoreSync for HeldCorruptPaymentRead {
        fn read(&self, primary: &str, secondary: &str, key: &str) -> io::Result<Vec<u8>> {
            if (primary, secondary) == (kv::PRIMARY, kv::PAYMENTS_SECONDARY)
                && key == self.target_key
            {
                self.entered.send(()).unwrap();
                let _ = self.release.lock().unwrap().recv_timeout(HOLD);
                return Ok(vec![0xff; 4]);
            }
            self.memory.read(primary, secondary, key)
        }

        fn write(
            &self,
            primary: &str,
            secondary: &str,
            key: &str,
            value: Vec<u8>,
        ) -> io::Result<()> {
            self.memory.write(primary, secondary, key, value)
        }

        fn remove(&self, primary: &str, secondary: &str, key: &str, lazy: bool) -> io::Result<()> {
            self.memory.remove(primary, secondary, key, lazy)
        }

        fn list(&self, primary: &str, secondary: &str) -> io::Result<Vec<String>> {
            self.memory.list(primary, secondary)
        }
    }

    impl PaginatedKVStoreSync for HeldCorruptPaymentRead {
        fn list_paginated(
            &self,
            primary: &str,
            secondary: &str,
            page_token: Option<PageToken>,
        ) -> io::Result<PaginatedListResponse> {
            self.memory.list_paginated(primary, secondary, page_token)
        }
    }

    impl BatchKVStoreSync for HeldCorruptPaymentRead {
        fn write_batch(&self, ops: Vec<BatchOp>) -> io::Result<()> {
            self.memory.write_batch(ops)
        }
    }

    #[test]
    fn a_loop_that_fails_mid_event_once_told_to_stop_fails_the_stop_with_its_error() {
        use tender_ldk_engine::bitcoin::secp256k1::{Secp256k1, SecretKey};
        use tender_ldk_engine::lightning_invoice::InvoiceBuilder;
        use tender_ldk_engine::lightning_types::payment::PaymentSecret;

        let esplora = StubEsplora::start();
        let settings = Settings {
            esplora_url: esplora.url().parse().unwrap(),
            log: LogSink::Facade,
            rgs_url: "http://127.0.0.1:1".parse().unwrap(),
            ..settings()
        };
        let payment_hash = PaymentHash([0xdd; 32]);
        let secp = Secp256k1::new();
        let key = SecretKey::from_slice(&[0x42; 32]).unwrap();
        let expired_invoice = InvoiceBuilder::new(Currency::Regtest)
            .description("expired".to_string())
            .payment_hash(payment_hash)
            .payment_secret(PaymentSecret([8; 32]))
            .timestamp(UNIX_EPOCH + Duration::from_secs(1))
            .expiry_time(Duration::from_secs(60))
            .min_final_cltv_expiry_delta(144)
            .build_signed(|digest| secp.sign_ecdsa_recoverable(digest, &key))
            .unwrap();
        let (entered, entering) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        let store = Arc::new(HeldCorruptPaymentRead {
            memory: Arc::new(Memory::default()),
            target_key: kv::payment_hash_key(payment_hash),
            entered,
            release: std::sync::Mutex::new(released),
        });

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .unwrap();
        let handle = runtime.handle().clone();
        let stopped = runtime.block_on(async move {
            let wallet = Wallet::start_with_store(
                &settings,
                vector(),
                PaginatedKVStoreSyncWrapper(store),
                handle,
                unexpected_fail_stop,
            )
            .await
            .unwrap();
            wallet
                .kv
                .write_invoice(payment_hash, &expired_invoice.to_string(), None)
                .await
                .unwrap();
            let deadline = wallet.events.reserve_deadline().await.unwrap();
            deadline.send(payment_hash, Duration::ZERO);
            tokio::task::spawn_blocking(move || entering.recv_timeout(HOLD))
                .await
                .unwrap()
                .expect("the loop never began checking the expired invoice");
            let mut stopping = std::pin::pin!(wallet.stop());
            tokio::select! {
                biased;
                _ = &mut stopping => panic!("stopped while the loop was mid-event"),
                () = std::future::ready(()) => {}
            }
            release.send(()).unwrap();
            stopping.await
        });
        assert!(
            matches!(
                &stopped,
                Err(StopError::Events(unhandled))
                    if matches!(&**unhandled, Unhandled::Expiry { payment_hashes, .. }
                        if payment_hashes == &[payment_hash])
            ),
            "{stopped:?}"
        );
    }

    #[test]
    fn a_stop_reports_the_loop_error_alone_once_the_node_stopped() {
        let unhandled = Arc::new(Unhandled::LoopDropped);
        assert!(matches!(
            StopError::of(
                Ok(StopOutcome::Drained { quiescent: true }),
                Some(Arc::clone(&unhandled)),
            ),
            Err(StopError::Events(events)) if Arc::ptr_eq(&events, &unhandled)
        ));
        assert!(StopError::of(Ok(StopOutcome::Drained { quiescent: true }), None).is_ok());
        let unquiescent = StopError::of(
            Ok(StopOutcome::Drained { quiescent: false }),
            Some(Arc::clone(&unhandled)),
        )
        .unwrap_err();
        assert!(!unquiescent.is_quiescent());
        assert!(matches!(
            unquiescent,
            StopError::NotQuiescent { unhandled: Some(events) }
                if Arc::ptr_eq(&events, &unhandled)
        ));
    }

    #[test]
    fn a_failed_node_stop_carries_how_the_loop_ended() {
        let unhandled = Arc::new(Unhandled::LoopDropped);
        let with_events = StopError::of(
            Ok(StopOutcome::NodeFailed {
                quiescent: true,
                source: NodeError::NotRunning,
            }),
            Some(Arc::clone(&unhandled)),
        )
        .unwrap_err();
        assert!(with_events.is_quiescent());
        assert!(matches!(
            with_events,
            StopError::Node {
                quiescent: true,
                source: NodeError::NotRunning,
                unhandled: Some(events),
            } if Arc::ptr_eq(&events, &unhandled)
        ));
        let unquiescent = StopError::of(
            Ok(StopOutcome::NodeFailed {
                quiescent: false,
                source: NodeError::NotRunning,
            }),
            None,
        )
        .unwrap_err();
        assert!(!unquiescent.is_quiescent());
        assert!(matches!(
            unquiescent,
            StopError::Node {
                quiescent: false,
                source: NodeError::NotRunning,
                unhandled: None,
            }
        ));
        assert!(matches!(
            StopError::of(Err(cancelled()), Some(Arc::clone(&unhandled))),
            Err(StopError::Shutdown { source, unhandled: Some(events) })
                if source.is_cancelled() && Arc::ptr_eq(&events, &unhandled)
        ));
        assert!(matches!(
            StopError::of(Err(cancelled()), None),
            Err(StopError::Shutdown {
                unhandled: None,
                ..
            })
        ));
    }

    #[test]
    fn a_stop_whose_write_tasks_outlast_the_wait_counts_them_and_keeps_the_loop_error() {
        let unhandled = event_unhandled();
        let stopped = StopError::of(
            Ok(StopOutcome::DetachedTimedOut { remaining: 2 }),
            Some(Arc::clone(&unhandled)),
        );
        let Err(error) = stopped else {
            panic!("{stopped:?}");
        };
        assert!(!error.is_quiescent());
        assert!(
            matches!(
                &error,
                StopError::DetachedTasksTimedOut { remaining: 2, unhandled: Some(events), waited }
                    if Arc::ptr_eq(events, &unhandled) && *waited == Duration::from_secs(10)
            ),
            "{error:?}"
        );
        assert_eq!(
            report::causes(&error),
            format!(
                "the node stopped, but 2 of the wallet's write tasks still ran after 10s (the \
                 wallet's event loop had ended on: reading node state for an activity entry: {})",
                NodeError::PersistenceFailed
            )
        );
    }

    /// A loop error with a cause of its own, which a message must keep.
    fn event_unhandled() -> Arc<Unhandled> {
        Arc::new(Unhandled::ActivityNode(NodeError::PersistenceFailed))
    }

    #[test]
    fn a_loop_error_alone_is_reported_with_its_causes() {
        let error = StopError::Events(event_unhandled());
        assert!(error.is_quiescent());
        assert_eq!(
            report::causes(&error),
            format!(
                "the event loop ended on an error: reading node state for an activity entry: {}",
                NodeError::PersistenceFailed
            )
        );
    }

    #[test]
    fn a_failed_node_stop_is_reported_with_the_causes_of_both_errors() {
        let failed = |unhandled| {
            report::causes(&StopError::Node {
                quiescent: false,
                source: NodeError::NotRunning,
                unhandled,
            })
        };
        assert_eq!(
            failed(Some(event_unhandled())),
            format!(
                "stopping the node (the wallet's event loop had ended on: reading node state for \
                 an activity entry: {}): {}",
                NodeError::PersistenceFailed,
                NodeError::NotRunning
            )
        );
        assert_eq!(
            failed(None),
            format!("stopping the node: {}", NodeError::NotRunning)
        );
    }

    #[test]
    fn a_stop_the_runtime_cut_off_is_reported_with_the_causes_of_both_errors() {
        let cut_off = |unhandled| {
            let source = cancelled();
            let cause = source.to_string();
            let error = StopError::Shutdown { source, unhandled };
            (report::causes(&error), cause)
        };
        let (reported, cause) = cut_off(Some(event_unhandled()));
        assert_eq!(
            reported,
            format!(
                "stopping the node: the runtime shut down (the wallet's event loop had ended on: \
                 reading node state for an activity entry: {}): {cause}",
                NodeError::PersistenceFailed
            )
        );
        let (reported, cause) = cut_off(None);
        assert_eq!(
            reported,
            format!("stopping the node: the runtime shut down: {cause}")
        );
    }

    #[test]
    fn max_response_bytes_caps_both_esplora_clients_and_defaults_to_none() {
        let cap = EsploraLimits::MIN_RESPONSE_BYTES;
        let pad = " ".repeat(cap as usize);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let handle = runtime.handle().clone();

        // `/fee-estimates` goes through `bdk_client_builder` (LDK Node `src/chain/esplora.rs:394`).
        let fee_esplora = StubEsplora::start_with(
            format!(r#"{{"1":1.0,"144":1.0}}{pad}"#),
            r#"{"in_best_chain":true,"height":0,"next_best":null}"#.to_string(),
        );
        let base_fee = Settings {
            esplora_url: fee_esplora.url().parse().unwrap(),
            log: LogSink::Facade,
            rgs_url: "http://127.0.0.1:1".parse().unwrap(),
            ..settings()
        };
        let capped_fee = Settings {
            esplora_limits: EsploraLimits::default()
                .with_max_response_bytes(cap)
                .unwrap(),
            ..base_fee.clone()
        };
        runtime.block_on(async {
            let refused = Wallet::start_with_store(
                &capped_fee,
                vector(),
                PaginatedKVStoreSyncWrapper(Arc::new(Memory::default())),
                handle.clone(),
                unexpected_fail_stop,
            )
            .await;
            assert!(matches!(
                refused,
                Err(StartError::Start {
                    source: NodeError::FeerateEstimationUpdateFailed,
                    ..
                })
            ));
            let wallet = Wallet::start_with_store(
                &base_fee,
                vector(),
                PaginatedKVStoreSyncWrapper(Arc::new(Memory::default())),
                handle.clone(),
                unexpected_fail_stop,
            )
            .await
            .unwrap();
            wallet.stop().await.unwrap();
        });

        // `/block/:hash/status` goes through `ldk_client_builder` (rust-lightning `5db304c7b`, `lightning-transaction-sync/src/esplora.rs:276`).
        let ldk_esplora = StubEsplora::start_with(
            r#"{"1":1.0,"144":1.0}"#.to_string(),
            format!(r#"{{"in_best_chain":true,"height":0,"next_best":null}}{pad}"#),
        );
        let base_ldk = Settings {
            esplora_url: ldk_esplora.url().parse().unwrap(),
            log: LogSink::Facade,
            rgs_url: "http://127.0.0.1:1".parse().unwrap(),
            ..settings()
        };
        let capped_ldk = Settings {
            esplora_limits: EsploraLimits::default()
                .with_max_response_bytes(cap)
                .unwrap(),
            ..base_ldk.clone()
        };
        runtime.block_on(async {
            let refused = Wallet::start_with_store(
                &capped_ldk,
                vector(),
                PaginatedKVStoreSyncWrapper(Arc::new(Memory::default())),
                handle.clone(),
                unexpected_fail_stop,
            )
            .await;
            assert!(matches!(
                refused,
                Err(StartError::Start {
                    source: NodeError::TxSyncFailed,
                    ..
                })
            ));
            let wallet = Wallet::start_with_store(
                &base_ldk,
                vector(),
                PaginatedKVStoreSyncWrapper(Arc::new(Memory::default())),
                handle.clone(),
                unexpected_fail_stop,
            )
            .await
            .unwrap();
            wallet.stop().await.unwrap();
        });
    }

    #[test]
    fn a_start_with_a_hosts_store_runs_exclusive_startup_repair_before_start() {
        use tender_ldk_engine::bitcoin::secp256k1::{Secp256k1, SecretKey};
        use tender_ldk_engine::lightning_invoice::InvoiceBuilder;
        use tender_ldk_engine::lightning_types::payment::PaymentSecret;

        let settings = Settings {
            esplora_url: "http://127.0.0.1:1".parse().unwrap(),
            log: LogSink::Facade,
            ..settings()
        };
        let memory = Arc::new(Memory::default());
        memory
            .write(
                kv::PRIMARY,
                kv::META_SECONDARY,
                kv::SCHEMA_VERSION_KEY,
                kv::SchemaVersion {
                    version: kv::SCHEMA_VERSION,
                    network: Network::Regtest,
                }
                .encode(),
            )
            .unwrap();
        let orphan_key = kv::payment_hash_key(PaymentHash([0xee; 32]));
        memory
            .write(
                kv::PRIMARY,
                kv::OPEN_INVOICES_SECONDARY,
                &orphan_key,
                kv::encode_open_invoice(Duration::from_secs(1_700_000_000), kv::Capacity::Existing),
            )
            .unwrap();

        let secp = Secp256k1::new();
        let secret_key = SecretKey::from_slice(&[0x42; 32]).unwrap();
        let expired_hash = PaymentHash([0xdd; 32]);
        let expired_invoice = InvoiceBuilder::new(Currency::Regtest)
            .description("expired".to_string())
            .payment_hash(expired_hash)
            .payment_secret(PaymentSecret([8; 32]))
            .duration_since_epoch(Duration::from_secs(1_700_000_000))
            .expiry_time(Duration::from_secs(60))
            .min_final_cltv_expiry_delta(144)
            .build_signed(|digest| secp.sign_ecdsa_recoverable(digest, &secret_key))
            .unwrap();
        let expired_key = kv::payment_hash_key(expired_hash);
        memory
            .write(
                kv::PRIMARY,
                kv::INVOICES_SECONDARY,
                &expired_key,
                kv::encode_invoice_record(&expired_invoice.to_string(), None),
            )
            .unwrap();
        memory
            .write(
                kv::PRIMARY,
                kv::OPEN_INVOICES_SECONDARY,
                &expired_key,
                kv::encode_open_invoice(Duration::from_secs(1_700_000_060), kv::Capacity::Existing),
            )
            .unwrap();

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let started = runtime.block_on(Wallet::start_with_store(
            &settings,
            vector(),
            PaginatedKVStoreSyncWrapper(Arc::clone(&memory)),
            runtime.handle().clone(),
            unexpected_fail_stop,
        ));
        assert!(refused_with_no_chain_source(&started));
        for key in [&orphan_key, &expired_key] {
            assert_eq!(
                memory
                    .read(kv::PRIMARY, kv::OPEN_INVOICES_SECONDARY, key)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::NotFound
            );
        }
        assert!(
            memory
                .read(kv::PRIMARY, kv::INVOICES_SECONDARY, &expired_key)
                .is_ok()
        );
    }

    #[test]
    fn a_start_passes_over_an_unreadable_splice_in_record_and_balance_shows_uncounted() {
        use tender_core::fee_rate::FeeRate;
        use tender_ldk_engine::UserSpliceId;

        use crate::kv::{SpliceInRecord, SpliceInRecordState};

        let esplora = StubEsplora::start();
        let settings = Settings {
            esplora_url: esplora.url().parse().unwrap(),
            log: LogSink::Facade,
            rgs_url: "http://127.0.0.1:1".parse().unwrap(),
            ..settings()
        };
        let memory = Arc::new(Memory::default());
        memory
            .write(
                kv::PRIMARY,
                kv::META_SECONDARY,
                kv::SCHEMA_VERSION_KEY,
                kv::SchemaVersion {
                    version: kv::SCHEMA_VERSION,
                    network: Network::Regtest,
                }
                .encode(),
            )
            .unwrap();
        let unreadable_key = kv::user_splice_id_key(UserSpliceId(1));
        let unreadable = vec![kv::SPLICE_IN_RECORD_VERSION + 1, 0];
        memory
            .write(
                kv::PRIMARY,
                kv::SPLICE_INS_SECONDARY,
                &unreadable_key,
                unreadable.clone(),
            )
            .unwrap();
        let orphan = SpliceInRecord {
            user_splice_id: UserSpliceId(2),
            rate: FeeRate::from_sat_per_kwu(500),
            contribution: None,
            state: SpliceInRecordState::Negotiating,
        };

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (_, kv) = SharedStore::pair(PaginatedKVStoreSyncWrapper(Arc::clone(&memory)));
        runtime.block_on(async {
            kv.write_splice_in(&orphan).await.unwrap();
            let wallet = Wallet::start_with_store(
                &settings,
                vector(),
                PaginatedKVStoreSyncWrapper(Arc::clone(&memory)),
                runtime.handle().clone(),
                unexpected_fail_stop,
            )
            .await
            .unwrap();
            let report = wallet.balance().await.unwrap();
            assert!(report.uncounted, "{report:?}");
            assert_eq!(report.pending, Vec::new());
            // Fails if the record ended the event loop.
            wallet.stop().await.unwrap();
        });
        // The repair ran on past the unreadable record to the orphan.
        assert_eq!(
            memory
                .keys(kv::PRIMARY, kv::SPLICE_INS_SECONDARY)
                .into_iter()
                .map(|(_, key)| key)
                .collect::<Vec<_>>(),
            std::slice::from_ref(&unreadable_key)
        );
        assert_eq!(
            memory
                .read(kv::PRIMARY, kv::SPLICE_INS_SECONDARY, &unreadable_key)
                .unwrap(),
            unreadable
        );
    }

    #[test]
    fn a_start_on_a_schema_1_store_interrupts_an_unsigned_send_and_passes_over_an_unreadable_one() {
        use tender_core::fee_rate::FeeRate;
        use tender_core::onchain_send::{Amount, FeeSelection};

        use crate::onchain_sends::tests::begin_unasked;
        use crate::onchain_sends::{
            Attempt, AttemptKind, OnchainSend, OnchainSendFailure, OnchainSendId, Recorded, Request,
        };

        let settings = Settings {
            esplora_url: "http://127.0.0.1:1".parse().unwrap(),
            log: LogSink::Facade,
            ..settings()
        };
        let schema = |version| {
            kv::SchemaVersion {
                version,
                network: Network::Regtest,
            }
            .encode()
        };
        let unreadable = OnchainSendId([1; 32]);
        let unsigned = OnchainSendId([2; 32]);
        let request = Request {
            address: "bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080"
                .parse::<bitcoin::Address<_>>()
                .unwrap()
                .assume_checked(),
            amount: Amount::All,
            fee: FeeSelection::default(),
        };
        let estimate = FeeRate::from_sat_per_kwu(500);
        let memory = Arc::new(Memory::default());
        let (_, kv) = SharedStore::pair(PaginatedKVStoreSyncWrapper(Arc::clone(&memory)));
        for (secondary, key, value) in [
            (kv::META_SECONDARY, kv::SCHEMA_VERSION_KEY, schema(1)),
            (
                kv::ONCHAIN_PAYMENTS_SECONDARY,
                &unreadable.to_string(),
                vec![0],
            ),
        ] {
            memory.write(kv::PRIMARY, secondary, key, value).unwrap();
        }

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let user_splice_id =
            runtime.block_on(begin_unasked(&kv, unsigned, request.clone(), estimate));
        let started = runtime.block_on(Wallet::start_with_store(
            &settings,
            vector(),
            PaginatedKVStoreSyncWrapper(Arc::clone(&memory)),
            runtime.handle().clone(),
            unexpected_fail_stop,
        ));
        assert!(refused_with_no_chain_source(&started));
        assert_eq!(
            runtime.block_on(kv.onchain_send(unsigned)).unwrap(),
            Some(OnchainSend {
                request,
                attempt: Attempt {
                    estimate,
                    kind: AttemptKind::SpliceOut(user_splice_id),
                    built: None,
                },
                next_direct_version: 0,
                replaced: Vec::new(),
                recorded: Recorded::Failed(OnchainSendFailure::Interrupted),
            })
        );
        let read = |secondary, key: &str| memory.read(kv::PRIMARY, secondary, key).unwrap();
        assert_eq!(
            read(kv::ONCHAIN_PAYMENTS_SECONDARY, &unreadable.to_string()),
            [0]
        );
        assert_eq!(read(kv::META_SECONDARY, kv::SCHEMA_VERSION_KEY), schema(7));
    }

    #[test]
    fn a_start_with_a_hosts_store_surfaces_repair_error_before_start() {
        struct FailOpenInvoicesList(Arc<Memory>);

        impl KVStoreSync for FailOpenInvoicesList {
            fn read(&self, primary: &str, secondary: &str, key: &str) -> io::Result<Vec<u8>> {
                self.0.read(primary, secondary, key)
            }

            fn write(
                &self,
                primary: &str,
                secondary: &str,
                key: &str,
                value: Vec<u8>,
            ) -> io::Result<()> {
                self.0.write(primary, secondary, key, value)
            }

            fn remove(
                &self,
                primary: &str,
                secondary: &str,
                key: &str,
                lazy: bool,
            ) -> io::Result<()> {
                self.0.remove(primary, secondary, key, lazy)
            }

            fn list(&self, primary: &str, secondary: &str) -> io::Result<Vec<String>> {
                if primary == kv::PRIMARY && secondary == kv::OPEN_INVOICES_SECONDARY {
                    return Err(io::Error::new(
                        io::ErrorKind::Other,
                        "injected list failure",
                    ));
                }
                self.0.list(primary, secondary)
            }
        }

        impl PaginatedKVStoreSync for FailOpenInvoicesList {
            fn list_paginated(
                &self,
                primary: &str,
                secondary: &str,
                page_token: Option<PageToken>,
            ) -> io::Result<PaginatedListResponse> {
                if primary == kv::PRIMARY && secondary == kv::OPEN_INVOICES_SECONDARY {
                    return Err(io::Error::new(
                        io::ErrorKind::Other,
                        "injected list failure",
                    ));
                }
                self.0.list_paginated(primary, secondary, page_token)
            }
        }

        impl BatchKVStoreSync for FailOpenInvoicesList {
            fn write_batch(&self, ops: Vec<BatchOp>) -> io::Result<()> {
                self.0.write_batch(ops)
            }
        }

        let settings = Settings {
            esplora_url: "http://127.0.0.1:1".parse().unwrap(),
            log: LogSink::Facade,
            ..settings()
        };
        let memory = Arc::new(Memory::default());
        memory
            .write(
                kv::PRIMARY,
                kv::META_SECONDARY,
                kv::SCHEMA_VERSION_KEY,
                kv::SchemaVersion {
                    version: kv::SCHEMA_VERSION,
                    network: Network::Regtest,
                }
                .encode(),
            )
            .unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let started = runtime.block_on(Wallet::start_with_store(
            &settings,
            vector(),
            PaginatedKVStoreSyncWrapper(Arc::new(FailOpenInvoicesList(memory))),
            runtime.handle().clone(),
            unexpected_fail_stop,
        ));
        assert!(matches!(
            started,
            Err(StartError::Repair(RepairError::Kv(KvError::Io { .. })))
        ));
    }

    #[test]
    fn a_start_with_a_hosts_store_holding_ldk_state_without_tender_namespace_is_refused() {
        let settings = Settings {
            esplora_url: "http://127.0.0.1:1".parse().unwrap(),
            log: LogSink::Facade,
            ..settings()
        };
        let memory = Arc::new(Memory::default());
        memory
            .write("bdk_wallet", "", "descriptor", vec![1])
            .unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let started = runtime.block_on(Wallet::start_with_store(
            &settings,
            vector(),
            PaginatedKVStoreSyncWrapper(Arc::clone(&memory)),
            runtime.handle().clone(),
            unexpected_fail_stop,
        ));
        assert!(matches!(
            started,
            Err(StartError::Kv(KvError::TenderNamespaceMissing {
                evidence: WipeEvidence::LdkKey {
                    primary,
                    secondary,
                    key,
                }
            })) if primary == "bdk_wallet" && secondary.is_empty() && key == "descriptor"
        ));
    }

    #[test]
    fn a_wallets_files_all_live_in_its_networks_directory() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDataDir::new("network-files");
        let signet = dir.data_dir().network_dir(Network::Signet);
        let settings = Settings {
            network: Network::Signet,
            // Nothing listens there.
            esplora_url: "http://127.0.0.1:1".parse().unwrap(),
            ..settings()
        };
        let created = Mnemonic::create(&signet).unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            // No chain source answers, so the start fails once the build has written its files.
            let started = Wallet::start(
                &settings,
                &dir.data_dir(),
                created,
                runtime.handle().clone(),
                unexpected_fail_stop,
            )
            .await;
            assert!(refused_with_no_chain_source(&started));
        });
        let sqlite_file = tender_ldk_engine::io::sqlite_store::SQLITE_DB_FILE_NAME;
        let written = files(std::path::Path::new(dir.data_dir().as_ref()));
        for name in [
            lock::LOCK_FILE,
            mnemonic::FILE,
            store_mode::FILE,
            sqlite_file,
            "ldk_node.log",
        ] {
            assert!(written.contains(&signet.file(name)), "{name}: {written:?}");
        }
        assert!(!signet.file("wallet.sqlite").exists());
        for name in [sqlite_file, store_mode::FILE] {
            let mode = std::fs::metadata(signet.file(name))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "{name}");
        }
        assert_eq!(
            store_mode::read(&signet).unwrap(),
            Some(store_mode::StoreMode {
                backend: StoreBackend::Sqlite,
                state: StoreModeState::Ready,
            })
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
        assert_eq!(config(&settings(), None).listening_addresses, None);
    }

    fn on(network: Network, data_dir: Option<&DataDir>) -> Config {
        let dir = data_dir.map(|dir| dir.network_dir(network));
        config(
            &Settings {
                network,
                ..settings()
            },
            dir.as_ref(),
        )
    }

    #[test]
    fn regtest_runs_ldk_node_on_regtest_in_its_own_directory() {
        let data_dir: DataDir = "/wallet".parse().unwrap();
        let config = on(Network::Regtest, Some(&data_dir));
        assert_eq!(config.network, tender_ldk_engine::bitcoin::Network::Regtest);
        assert_eq!(config.storage_dir_path, "/wallet/regtest");
    }

    #[test]
    fn signet_runs_ldk_node_on_signet_in_its_own_directory() {
        let data_dir: DataDir = "/wallet".parse().unwrap();
        let config = on(Network::Signet, Some(&data_dir));
        assert_eq!(config.network, tender_ldk_engine::bitcoin::Network::Signet);
        assert_eq!(config.storage_dir_path, "/wallet/signet");
    }

    #[test]
    fn a_host_store_leaves_ldk_nodes_storage_dir_path_empty() {
        assert_eq!(on(Network::Regtest, None).storage_dir_path, "");
    }

    #[test]
    fn the_lsps_splices_lock_at_once_and_the_wallets_own_after_a_confirmation() {
        let cfg = config(&settings(), None);
        assert_eq!(cfg.inbound_splice_min_depth, Some(0));
        assert_eq!(cfg.outbound_splice_min_depth, Some(1));
    }

    #[test]
    fn the_wallets_contributions_join_only_its_own_splices() {
        assert_eq!(
            config(&settings(), None).contribute_only_to_own_splices,
            Some(true)
        );
    }

    #[test]
    fn the_sync_and_splice_status_events_are_on() {
        let cfg = config(&settings(), None);
        assert!(cfg.emit_onchain_wallet_synced_events);
        assert!(cfg.emit_splice_tx_status_changed_events);
    }

    #[test]
    fn the_log_facade_writes_no_log_file_in_the_data_dir() {
        let dir = TempDataDir::new("log-facade");
        let settings = Settings {
            esplora_url: "http://127.0.0.1:1".parse().unwrap(),
            log: LogSink::Facade,
            ..settings()
        };
        let created = Mnemonic::create(&dir.0).unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let started = Wallet::start(
                &settings,
                &dir.data_dir(),
                created,
                runtime.handle().clone(),
                unexpected_fail_stop,
            )
            .await;
            assert!(refused_with_no_chain_source(&started));
        });
        assert!(!dir.0.file("ldk_node.log").exists());
    }

    #[test]
    fn a_configured_log_file_writes_there_instead_of_the_default() {
        let dir = TempDataDir::new("log-custom-file");
        let custom = dir.0.file("custom.log");
        let settings = Settings {
            esplora_url: "http://127.0.0.1:1".parse().unwrap(),
            log: LogSink::File {
                path: Some(custom.display().to_string().parse().unwrap()),
                max_level: Some(LogLevel::Info),
            },
            ..settings()
        };
        let created = Mnemonic::create(&dir.0).unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let started = Wallet::start(
                &settings,
                &dir.data_dir(),
                created,
                runtime.handle().clone(),
                unexpected_fail_stop,
            )
            .await;
            assert!(refused_with_no_chain_source(&started));
        });
        assert!(custom.exists());
        let written = std::fs::read_to_string(&custom).unwrap();
        assert_ne!(written, "");
        assert!(!written.contains(" DEBUG "), "{written}");
        assert!(!dir.0.file("ldk_node.log").exists());
    }

    #[test]
    fn the_network_graph_is_laid_out_for_size_only_with_compact_graph() {
        use tender_ldk_engine::lightning::routing::gossip::{ChannelInfo, ChannelUpdateInfo};

        let alignments = (align_of::<ChannelInfo>(), align_of::<ChannelUpdateInfo>());
        if cfg!(feature = "compact-graph") {
            assert!(alignments.0 < 128 && alignments.1 < 32, "{alignments:?}");
        } else {
            assert_eq!(alignments, (128, 32));
        }
    }

    #[test]
    fn host_store_refuses_force_close_but_allows_cooperative_close() {
        let esplora = StubEsplora::start();
        let settings = Settings {
            esplora_url: esplora.url().parse().unwrap(),
            log: LogSink::Facade,
            rgs_url: "http://127.0.0.1:1".parse().unwrap(),
            ..settings()
        };
        let memory = Arc::new(Memory::default());
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let handle = runtime.handle().clone();
        runtime.block_on(async move {
            let wallet = Wallet::start_with_store(
                &settings,
                vector(),
                PaginatedKVStoreSyncWrapper(Arc::clone(&memory)),
                handle,
                unexpected_fail_stop,
            )
            .await
            .unwrap();
            assert!(matches!(
                wallet.force_close_channel(None).await,
                Err(CloseError::StoreFreshnessUnproven)
            ));
            assert!(matches!(
                wallet.force_close_channel(Some(ChannelId([1; 32]))).await,
                Err(CloseError::StoreFreshnessUnproven)
            ));
            assert!(matches!(
                wallet.close_channel(None).await,
                Err(CloseError::NoChannel)
            ));
            wallet.stop().await.unwrap();
        });
    }

    #[cfg(feature = "storage-sqlite")]
    #[test]
    fn local_sqlite_store_allows_force_close_past_freshness_guard() {
        let esplora = StubEsplora::start();
        let dir = TempDataDir::new("sqlite-force-close");
        let regtest = dir.data_dir().network_dir(Network::Regtest);
        let settings = Settings {
            esplora_url: esplora.url().parse().unwrap(),
            log: LogSink::Facade,
            rgs_url: "http://127.0.0.1:1".parse().unwrap(),
            ..settings()
        };
        let created = Mnemonic::create(&regtest).unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let handle = runtime.handle().clone();
        runtime.block_on(async move {
            let wallet = Wallet::start(
                &settings,
                &dir.data_dir(),
                created,
                handle,
                unexpected_fail_stop,
            )
            .await
            .unwrap();
            let slot_held = wallet.splice_slot.start().await;
            let started = std::time::Instant::now();
            assert!(matches!(
                wallet.force_close_channel(None).await,
                Err(CloseError::NoChannel)
            ));
            assert!(started.elapsed() < Duration::from_secs(1));
            drop(slot_held);
            wallet.stop().await.unwrap();
        });
    }

    #[cfg(feature = "storage-sqlite")]
    #[test]
    fn a_clean_stop_checkpoints_and_unlinks_sqlite_wal_before_returning() {
        let esplora = StubEsplora::start();
        let dir = TempDataDir::new("sqlite-clean-stop-wal");
        let regtest = dir.data_dir().network_dir(Network::Regtest);
        let settings = Settings {
            esplora_url: esplora.url().parse().unwrap(),
            log: LogSink::Facade,
            rgs_url: "http://127.0.0.1:1".parse().unwrap(),
            ..settings()
        };
        let created = Mnemonic::create(&regtest).unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let handle = runtime.handle().clone();
        let db_name = tender_ldk_engine::io::sqlite_store::SQLITE_DB_FILE_NAME;
        let db_path = regtest.file(db_name);
        let wal_path = regtest.file(&format!("{db_name}-wal"));
        let shm_path = regtest.file(&format!("{db_name}-shm"));
        runtime.block_on(async move {
            let wallet = Wallet::start(
                &settings,
                &dir.data_dir(),
                created,
                handle,
                unexpected_fail_stop,
            )
            .await
            .unwrap();
            assert!(db_path.exists());
            assert!(wal_path.exists());
            assert!(shm_path.exists());

            wallet.stop().await.unwrap();

            assert!(db_path.exists());
            assert!(!wal_path.exists());
            assert!(!shm_path.exists());
        });
    }

    struct BlockingActivityScanStore {
        inner: PaginatedKVStoreSyncWrapper<Arc<Memory>>,
        scan_started: Arc<tokio::sync::Notify>,
        scan_dropped: Arc<std::sync::atomic::AtomicBool>,
    }

    impl tender_ldk_engine::lightning::util::persist::KVStore for BlockingActivityScanStore {
        fn read(
            &self,
            primary_namespace: &str,
            secondary_namespace: &str,
            key: &str,
        ) -> impl Future<Output = io::Result<Vec<u8>>> + 'static + Send {
            self.inner.read(primary_namespace, secondary_namespace, key)
        }

        fn write(
            &self,
            primary_namespace: &str,
            secondary_namespace: &str,
            key: &str,
            buf: Vec<u8>,
        ) -> impl Future<Output = io::Result<()>> + 'static + Send {
            self.inner
                .write(primary_namespace, secondary_namespace, key, buf)
        }

        fn remove(
            &self,
            primary_namespace: &str,
            secondary_namespace: &str,
            key: &str,
            lazy: bool,
        ) -> impl Future<Output = io::Result<()>> + 'static + Send {
            self.inner
                .remove(primary_namespace, secondary_namespace, key, lazy)
        }

        fn list(
            &self,
            primary_namespace: &str,
            secondary_namespace: &str,
        ) -> impl Future<Output = io::Result<Vec<String>>> + 'static + Send {
            self.inner.list(primary_namespace, secondary_namespace)
        }
    }

    impl PaginatedKVStore for BlockingActivityScanStore {
        fn list_paginated(
            &self,
            primary_namespace: &str,
            secondary_namespace: &str,
            page_token: Option<PageToken>,
        ) -> impl Future<Output = io::Result<PaginatedListResponse>> + 'static + Send {
            use std::sync::atomic::{AtomicBool, Ordering};

            struct DropFlag(Arc<AtomicBool>);
            impl Drop for DropFlag {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::Release);
                }
            }

            let block =
                primary_namespace == kv::PRIMARY && secondary_namespace == kv::ACTIVITY_SECONDARY;
            let scan_started = Arc::clone(&self.scan_started);
            let scan_dropped = Arc::clone(&self.scan_dropped);
            let fallback = (!block).then(|| {
                self.inner
                    .list_paginated(primary_namespace, secondary_namespace, page_token)
            });
            async move {
                if let Some(future) = fallback {
                    return future.await;
                }
                let _flag = DropFlag(scan_dropped);
                scan_started.notify_one();
                std::future::pending().await
            }
        }
    }

    impl BatchKVStore for BlockingActivityScanStore {
        fn write_batch(
            &self,
            ops: Vec<BatchOp>,
        ) -> impl Future<Output = io::Result<()>> + 'static + Send {
            self.inner.write_batch(ops)
        }
    }

    #[test]
    fn a_clean_stop_cancels_a_blocked_activity_index_scan_and_releases_the_store() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::sync::Notify;

        let esplora = StubEsplora::start();
        let settings = Settings {
            esplora_url: esplora.url().parse().unwrap(),
            log: LogSink::Facade,
            rgs_url: "http://127.0.0.1:1".parse().unwrap(),
            ..settings()
        };
        let memory = Arc::new(Memory::default());
        let scan_started = Arc::new(Notify::new());
        let scan_dropped = Arc::new(AtomicBool::new(false));
        let store = BlockingActivityScanStore {
            inner: PaginatedKVStoreSyncWrapper(Arc::clone(&memory)),
            scan_started: Arc::clone(&scan_started),
            scan_dropped: Arc::clone(&scan_dropped),
        };
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let handle = runtime.handle().clone();
        runtime.block_on(async move {
            let started = scan_started.notified();
            let wallet =
                Wallet::start_with_store(&settings, vector(), store, handle, unexpected_fail_stop)
                    .await
                    .unwrap();
            tokio::time::timeout(Duration::from_secs(5), started)
                .await
                .unwrap();
            assert!(!scan_dropped.load(Ordering::Acquire));

            let stop_began = Instant::now();
            wallet.stop().await.unwrap();
            assert!(stop_began.elapsed() < Duration::from_secs(5));
            assert!(scan_dropped.load(Ordering::Acquire));
            assert_eq!(Arc::strong_count(&memory), 1);
        });
    }

    #[test]
    fn cancelled_launch_drops_started_cleanly_without_deadlock_while_callback_holds_node() {
        let esplora = StubEsplora::start();
        let settings = offline(&esplora);
        let memory = Arc::new(Memory::default());
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let handle = runtime.handle().clone();
        let started = build_and_start(
            &settings,
            None,
            &vector(),
            &handle,
            PaginatedKVStoreSyncWrapper(Arc::clone(&memory)),
            false,
            || Ok(()),
            unexpected_fail_stop,
        )
        .unwrap();
        let node = Arc::clone(&started.inner.as_ref().unwrap().node);
        let weak_node = Arc::downgrade(&node);
        assert!(node.status().is_running);

        runtime.block_on(async move {
            // Hold an upgraded Arc<Node> on a task (like an in-flight on_event callback) until
            // Started::drop's spawned async stop_async brings the node down.
            let callback = tokio::spawn(async move {
                while node.status().is_running {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                drop(node);
            });
            drop(started);
            tokio::time::timeout(Duration::from_secs(10), callback)
                .await
                .expect("Started::drop deadlocked while callback held Arc<Node>")
                .unwrap();
            // Wait for Started::drop's spawned cleanup task to drop its final Arc<Node>.
            let deadline = Instant::now() + Duration::from_secs(10);
            while weak_node.strong_count() > 0 {
                assert!(
                    Instant::now() < deadline,
                    "Arc<Node> leaked after Started::drop"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
    }

    #[derive(Clone, Default)]
    struct StallController {
        namespace: Arc<std::sync::Mutex<Option<(&'static str, &'static str)>>>,
        started: Arc<tokio::sync::Notify>,
        dropped: Arc<std::sync::atomic::AtomicBool>,
    }

    impl StallController {
        fn clear(&self) {
            *self.namespace.lock().unwrap() = None;
        }

        async fn assert_cancels_on_drop<F: Future>(
            &self,
            namespace: (&'static str, &'static str),
            lookup: F,
        ) {
            use std::sync::atomic::Ordering;

            *self.namespace.lock().unwrap() = Some(namespace);
            self.dropped.store(false, Ordering::Release);
            let mut lookup = Box::pin(lookup);
            let started = self.started.notified();
            tokio::time::timeout(Duration::from_secs(5), async {
                tokio::select! {
                    _ = &mut lookup => panic!("stalled {namespace:?} read returned"),
                    () = started => {}
                }
            })
            .await
            .unwrap();
            assert!(!self.dropped.load(Ordering::Acquire));
            drop(lookup);
            assert!(self.dropped.load(Ordering::Acquire));
        }
    }

    struct StallingReadStore {
        inner: PaginatedKVStoreSyncWrapper<Arc<Memory>>,
        stall: StallController,
    }

    impl tender_ldk_engine::lightning::util::persist::KVStore for StallingReadStore {
        fn read(
            &self,
            primary_namespace: &str,
            secondary_namespace: &str,
            key: &str,
        ) -> impl Future<Output = io::Result<Vec<u8>>> + 'static + Send {
            use std::sync::atomic::{AtomicBool, Ordering};

            struct DropFlag(Arc<AtomicBool>);
            impl Drop for DropFlag {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::Release);
                }
            }

            let stall = self
                .stall
                .namespace
                .lock()
                .unwrap()
                .is_some_and(|(primary, secondary)| {
                    primary == primary_namespace && secondary == secondary_namespace
                });
            let started = Arc::clone(&self.stall.started);
            let dropped = Arc::clone(&self.stall.dropped);
            let fallback =
                (!stall).then(|| self.inner.read(primary_namespace, secondary_namespace, key));
            async move {
                if let Some(future) = fallback {
                    return future.await;
                }
                let _flag = DropFlag(dropped);
                started.notify_one();
                std::future::pending().await
            }
        }

        fn write(
            &self,
            primary_namespace: &str,
            secondary_namespace: &str,
            key: &str,
            buf: Vec<u8>,
        ) -> impl Future<Output = io::Result<()>> + 'static + Send {
            self.inner
                .write(primary_namespace, secondary_namespace, key, buf)
        }

        fn remove(
            &self,
            primary_namespace: &str,
            secondary_namespace: &str,
            key: &str,
            lazy: bool,
        ) -> impl Future<Output = io::Result<()>> + 'static + Send {
            self.inner
                .remove(primary_namespace, secondary_namespace, key, lazy)
        }

        fn list(
            &self,
            primary_namespace: &str,
            secondary_namespace: &str,
        ) -> impl Future<Output = io::Result<Vec<String>>> + 'static + Send {
            self.inner.list(primary_namespace, secondary_namespace)
        }
    }

    impl PaginatedKVStore for StallingReadStore {
        fn list_paginated(
            &self,
            primary_namespace: &str,
            secondary_namespace: &str,
            page_token: Option<PageToken>,
        ) -> impl Future<Output = io::Result<PaginatedListResponse>> + 'static + Send {
            self.inner
                .list_paginated(primary_namespace, secondary_namespace, page_token)
        }
    }

    impl BatchKVStore for StallingReadStore {
        fn write_batch(
            &self,
            ops: Vec<BatchOp>,
        ) -> impl Future<Output = io::Result<()>> + 'static + Send {
            self.inner.write_batch(ops)
        }
    }

    fn seed_schema_6_failed_send(memory: &Memory, payment_hash: PaymentHash, reason: Reason) {
        use tender_ldk_engine::lightning::ln::channelmanager::PaymentId;
        use tender_ldk_engine::lightning::util::ser::Writeable;
        use tender_ldk_engine::payment::{
            PaymentDetails, PaymentDirection, PaymentKind, PaymentStatus,
        };

        memory
            .write(
                kv::PRIMARY,
                kv::META_SECONDARY,
                kv::SCHEMA_VERSION_KEY,
                kv::SchemaVersion {
                    version: 6,
                    network: Network::Regtest,
                }
                .encode(),
            )
            .unwrap();
        let older = PaymentDetails {
            id: PaymentId(payment_hash.0),
            kind: PaymentKind::Bolt11 {
                hash: payment_hash,
                preimage: None,
                secret: None,
                counterparty_skimmed_fee_msat: None,
            },
            amount_msat: Some(1_000_000),
            fee_paid_msat: None,
            direction: PaymentDirection::Outbound,
            status: PaymentStatus::Failed,
            latest_update_timestamp: 0,
        };
        memory
            .write("payments", "", &payment_hash.to_string(), older.encode())
            .unwrap();
        memory
            .write(
                kv::PRIMARY,
                kv::SENDS_SECONDARY,
                &kv::payment_hash_key(payment_hash),
                kv::encode_send_failure(reason),
            )
            .unwrap();
    }

    pub(crate) fn signed_test_invoice(payment_hash: PaymentHash) -> String {
        use tender_ldk_engine::bitcoin::secp256k1::{Secp256k1, SecretKey};
        use tender_ldk_engine::lightning_invoice::{Currency, InvoiceBuilder};
        use tender_ldk_engine::lightning_types::payment::PaymentSecret;

        let secp = Secp256k1::new();
        let key = SecretKey::from_slice(&[0x42; 32]).unwrap();
        InvoiceBuilder::new(Currency::Regtest)
            .description("async lookup".to_string())
            .payment_hash(payment_hash)
            .payment_secret(PaymentSecret([0x11; 32]))
            .current_timestamp()
            .expiry_time(Duration::from_secs(3_600))
            .min_final_cltv_expiry_delta(144)
            .build_signed(|digest| secp.sign_ecdsa_recoverable(digest, &key))
            .unwrap()
            .to_string()
    }

    #[test]
    fn invoice_and_payment_lookups_skip_the_blocking_pool_and_cancel_on_drop() {
        use tokio::sync::oneshot;

        let esplora = StubEsplora::start();
        let settings = offline(&esplora);
        let memory = Arc::new(Memory::default());
        let legacy_send = PaymentHash([0x7c; 32]);
        let route = Reason::from_ldk(Some(PaymentFailureReason::RouteNotFound));
        seed_schema_6_failed_send(&memory, legacy_send, route);
        let stall = StallController::default();
        let store = StallingReadStore {
            inner: PaginatedKVStoreSyncWrapper(Arc::clone(&memory)),
            stall: stall.clone(),
        };
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let handle = runtime.handle().clone();

        runtime.block_on(async move {
            let wallet =
                Wallet::start_with_store(&settings, vector(), store, handle, unexpected_fail_stop)
                    .await
                    .unwrap();

            let payment_hash = PaymentHash([0x5a; 32]);
            wallet
                .kv
                .write_invoice(payment_hash, &signed_test_invoice(payment_hash), None)
                .await
                .unwrap();

            let (entered_tx, entered_rx) = oneshot::channel();
            let (release_tx, release_rx) = oneshot::channel::<()>();
            let blocker = tokio::task::spawn_blocking(move || {
                let _ = entered_tx.send(());
                let _ = release_rx.blocking_recv();
            });
            entered_rx.await.unwrap();

            let timeout = Duration::from_secs(5);
            let invoice = tokio::time::timeout(timeout, wallet.invoice(payment_hash))
                .await
                .expect("Wallet::invoice stalled on saturated blocking pool")
                .unwrap()
                .expect("seeded invoice must be found");
            assert_eq!(invoice.bolt11().payment_hash(), payment_hash);
            assert_eq!(invoice.state(), InvoiceState::Open { failure: None });

            let unknown_send = PaymentHash([0x6b; 32]);
            let payment = tokio::time::timeout(timeout, wallet.payment(unknown_send))
                .await
                .expect("Wallet::payment stalled on saturated blocking pool")
                .unwrap();
            assert_eq!(payment, None);

            let legacy_payment = tokio::time::timeout(timeout, wallet.payment(legacy_send))
                .await
                .expect("legacy Wallet::payment stalled on saturated blocking pool")
                .unwrap();
            assert_eq!(
                legacy_payment,
                Some(Payment {
                    payment_hash: legacy_send,
                    amount: Some(Msat(1_000_000)),
                    state: SendState::Failed {
                        reason: Some(route),
                    },
                })
            );

            stall
                .assert_cancels_on_drop(
                    (kv::PRIMARY, "payment_hashes"),
                    wallet.invoice(payment_hash),
                )
                .await;
            stall
                .assert_cancels_on_drop(
                    (kv::PRIMARY, "payment_hashes"),
                    wallet.payment(unknown_send),
                )
                .await;
            stall
                .assert_cancels_on_drop((kv::PRIMARY, "payments"), wallet.payment(unknown_send))
                .await;

            stall.clear();
            let _ = release_tx.send(());
            blocker.await.unwrap();
            wallet.stop().await.unwrap();
        });
    }
}
