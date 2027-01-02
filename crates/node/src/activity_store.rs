//! Spec 04, Key layout and schema versioning, background activity index, and activity
//! checkpointing: persistence for `tender/activity` and `tender/activity_meta`.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tender_core::activity::{
    ActivityArithmeticError, ActivityCursor, ActivityEntry, ActivityId, ActivityIdError,
    ActivityKind, ActivityMeta, ActivityPage, ActivityStatus, ArithmeticOp, CheckpointPlan,
    CloseActivityStatus, ClosingType, ConfirmStatus, LnSendActivityStatus, MaxActivityEntries,
    NotSendFailure, OnchainActivityStatus, OnchainSendActivityStatus, OnchainSendId, PRUNE_BATCH,
    PendingCandidate, Priced, ReconcileInput, ReconcileOutcome, ReconcileSuspendReason,
    SendFailure, SettledSnapshotGate, SignedMsat, SpliceInActivityStatus, UnattributedBudget,
    UnattributedId, UserSpliceId, apply_checkpoint_phase1_to_settled_sum, confirm_across_syncs,
    plan_checkpoint, reconcile_settled, settled_delta_adjustment, unpend_key,
};
use tender_core::amount::Msat;
use tender_core::error::ErrorKind;
use tender_ldk_engine::bitcoin::hashes::Hash as _;
use tender_ldk_engine::bitcoin::{OutPoint, Txid};
use tender_ldk_engine::io::{BatchOp, MAX_BATCH_OPS};
use tender_ldk_engine::lightning::io;
use tender_ldk_engine::lightning::ln::channelmanager::PaymentId;
use tender_ldk_engine::lightning::ln::types::ChannelId;
use tender_ldk_engine::lightning::util::persist::PageToken;
use tender_ldk_engine::lightning_types::payment::PaymentHash;
use tokio::runtime::Handle;
use tokio::sync::{Mutex, OwnedMutexGuard};
use tokio::task::{JoinHandle, JoinSet};

use crate::invoices::InvalidCursorCause;
use crate::kv::{
    ACTIVITY_CHECKPOINT_KEY, ACTIVITY_META_SECONDARY, ACTIVITY_SECONDARY, KvError, KvOperation,
    KvStore, PRIMARY, kv_io, payment_hash_key, put_op, remove_op,
};

/// Of `checkpoint` and `close_txs_*`.
const ACTIVITY_META_VERSION: u8 = 1;
pub(crate) const ACTIVITY_RECORD_VERSION: u8 = 2;
const _: () = assert!(2 * PRUNE_BATCH < MAX_BATCH_OPS);
const INDEX_SCAN_STOP_WAIT: Duration = Duration::from_secs(2);
const SCAN_READ_CONCURRENCY: usize = 8;
const PAGE_READ_CONCURRENCY: usize = 8;

/// Tracks the active read-only activity index scan so shutdown can cancel it without failing
/// `Wallet::stop` or withholding a VSS lease release.
#[derive(Clone, Default)]
pub(crate) struct IndexScanTask {
    handle: Arc<std::sync::Mutex<Option<JoinHandle<()>>>>,
    ready: Arc<tokio::sync::Notify>,
}

impl IndexScanTask {
    /// Spawns `activity.run_index_scan()` unless a previous scan is still running.
    pub(crate) fn spawn(&self, runtime: &Handle, activity: ActivityStore, label: &'static str) {
        let mut slot = self
            .handle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot.as_ref().is_some_and(|handle| !handle.is_finished()) {
            return;
        }
        let ready = Arc::clone(&self.ready);
        let task = runtime.spawn(async move {
            match activity.run_index_scan().await {
                Ok(()) => ready.notify_one(),
                Err(err) => log::warn!("{label} failed: {err}"),
            }
        });
        *slot = Some(task);
    }

    pub(crate) fn ready_notifier(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.ready)
    }

    /// Aborts any active scan task and waits up to 2 s for that task to exit.
    pub(crate) async fn cancel_and_wait(&self) {
        let handle = self
            .handle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(handle) = handle {
            handle.abort();
            match tokio::time::timeout(INDEX_SCAN_STOP_WAIT, handle).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) if err.is_cancelled() => {}
                Ok(Err(err)) => log::warn!("activity index scan task did not finish: {err}"),
                Err(_) => log::warn!(
                    "activity index scan did not finish within {}s on stop",
                    INDEX_SCAN_STOP_WAIT.as_secs()
                ),
            }
        }
    }
}

/// Binary tag field whose byte value failed validation while decoding an activity record.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ActivityTagField {
    AnchorStatus,
    ChannelBalanceOption,
    ChannelIdOption,
    CloseStatus,
    ClosingType,
    DepositStatus,
    FailureOption,
    FeeOption,
    Finalized,
    FundingTxoOption,
    InBalance,
    IsCanonical,
    IsCoopClose,
    Kind,
    LnSendStatus,
    OnchainAmountOption,
    OnchainSendStatus,
    OpeningBalanceOption,
    PaymentHashOption,
    SettledAtHeightOption,
    SpliceInStatus,
    TxidOption,
    UnlockHeightOption,
}

impl fmt::Display for ActivityTagField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::AnchorStatus => "anchor_status",
            Self::ChannelBalanceOption => "channel_balance_option",
            Self::ChannelIdOption => "channel_id_option",
            Self::CloseStatus => "close_status",
            Self::ClosingType => "closing_type",
            Self::DepositStatus => "deposit_status",
            Self::FailureOption => "failure_option",
            Self::FeeOption => "fee_option",
            Self::Finalized => "finalized",
            Self::FundingTxoOption => "funding_txo_option",
            Self::InBalance => "in_balance",
            Self::IsCanonical => "is_canonical",
            Self::IsCoopClose => "is_coop_close",
            Self::Kind => "kind",
            Self::LnSendStatus => "ln_send_status",
            Self::OnchainAmountOption => "onchain_amount_option",
            Self::OnchainSendStatus => "onchain_send_status",
            Self::OpeningBalanceOption => "opening_balance_option",
            Self::PaymentHashOption => "payment_hash_option",
            Self::SettledAtHeightOption => "settled_at_height_option",
            Self::SpliceInStatus => "splice_in_status",
            Self::TxidOption => "txid_option",
            Self::UnlockHeightOption => "unlock_height_option",
        };
        f.write_str(name)
    }
}

/// Strict decoding failure for a `tender/activity` entry or `tender/activity_meta/checkpoint`.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum ActivityDecodeError {
    #[error("channel close metadata repeats txid {txid}")]
    DuplicateCloseTx { txid: Txid },
    #[error("activity checkpoint pending_delete repeats key {id}")]
    DuplicatePendingDelete { id: ActivityId },
    #[error("activity record is empty")]
    Empty,
    #[error("activity entry {id} is marked finalized while pending")]
    FinalizedPending { id: ActivityId },
    #[error("activity checkpoint pending_delete holds invalid key")]
    InvalidActivityId(#[source] ActivityIdError),
    #[error("activity record tag {tag} for {field} is invalid")]
    InvalidTag { field: ActivityTagField, tag: u8 },
    #[error("activity record at key {expected} encodes id {recorded}")]
    MismatchedId {
        expected: ActivityId,
        recorded: ActivityId,
    },
    #[error("activity record text is not valid UTF-8")]
    NotUtf8,
    #[error(
        "activity checkpoint pending_delete has {pending_count} keys, exceeding checkpoint_count {checkpoint_count}"
    )]
    PendingDeleteExceedsCheckpointCount {
        checkpoint_count: u64,
        pending_count: usize,
    },
    #[error("activity record has {count} unexpected trailing bytes")]
    TrailingBytes { count: usize },
    #[error("activity record is {len} bytes; expected at least {min_len}")]
    Truncated { len: usize, min_len: usize },
    #[error("activity record holds unknown outbound send failure code")]
    UnknownSendFailure(#[source] NotSendFailure),
    #[error("activity record format version {found} is unsupported (expected 1..={known})")]
    UnsupportedVersion { found: u8, known: u8 },
}

/// Why `tender/activity_meta/checkpoint` could not be read or decoded.
#[derive(Debug, thiserror::Error)]
pub enum CorruptMetaError {
    #[error(transparent)]
    Decode(ActivityDecodeError),
    #[error(transparent)]
    UnreadableValue(KvError),
}

/// Why an existing `tender/activity` row could not be decoded and was passed over.
#[derive(Debug, thiserror::Error)]
pub enum CorruptRowError {
    #[error(transparent)]
    Decode(ActivityDecodeError),
    #[error(transparent)]
    UnreadableValue(KvError),
}

/// Why one entry in a page of activity entries could not be returned as an [`ActivityEntry`].
#[derive(Debug, thiserror::Error)]
pub enum ActivityEntryError {
    #[error("activity record {PRIMARY}/{ACTIVITY_SECONDARY}/{key} ({id}) is corrupt")]
    CorruptRecord {
        id: ActivityId,
        key: String,
        #[source]
        source: ActivityDecodeError,
    },
    #[error("listed key {key:?} in {PRIMARY}/{ACTIVITY_SECONDARY} is not an activity id")]
    InvalidKey {
        key: String,
        #[source]
        source: ActivityIdError,
    },
    #[error("activity record {PRIMARY}/{ACTIVITY_SECONDARY}/{id} could not be read")]
    UnreadableValue {
        id: ActivityId,
        #[source]
        source: KvError,
    },
}

impl ActivityEntryError {
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::CorruptRecord { .. } | Self::InvalidKey { .. } | Self::UnreadableValue { .. } => {
                ErrorKind::Internal
            }
        }
    }
}

/// One entry in a paginated read of `tender/activity`, newest first by creation order.
#[derive(Debug)]
pub enum ActivityPageEntry {
    Entry(ActivityEntry),
    Problem {
        error: ActivityEntryError,
        id: Option<ActivityId>,
        key: String,
    },
}

/// Next-page cursor attached to a page failure once key listing succeeded.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ActivityPageNext<'a> {
    Cursor(&'a ActivityCursor),
    LastPage,
}

/// Why reading a page of `tender/activity` failed.
#[derive(Debug, thiserror::Error)]
pub enum ActivityPageError {
    #[error("reading {PRIMARY}/{ACTIVITY_META_SECONDARY}/{ACTIVITY_CHECKPOINT_KEY}")]
    CorruptMeta {
        next: Option<ActivityCursor>,
        #[source]
        source: Box<CorruptMetaError>,
    },
    #[error("invalid activity cursor {cursor}")]
    InvalidCursor {
        cursor: ActivityCursor,
        #[source]
        source: InvalidCursorCause,
    },
    #[error("reading activity storage")]
    Kv {
        next: Option<ActivityCursor>,
        #[source]
        source: KvError,
    },
    #[error("listing activity entries")]
    List {
        #[source]
        source: KvError,
    },
    #[error("reading activity entries: the runtime shut down")]
    Shutdown {
        next: Option<ActivityCursor>,
        #[source]
        source: tokio::task::JoinError,
    },
    #[error("reading activity entries: a read task did not finish")]
    Task {
        next: Option<ActivityCursor>,
        #[source]
        source: tokio::task::JoinError,
    },
}

impl ActivityPageError {
    #[expect(clippy::match_same_arms, reason = "arms keep the variants' order")]
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::CorruptMeta { .. } | Self::Kv { .. } | Self::List { .. } => ErrorKind::Internal,
            Self::InvalidCursor { .. } => ErrorKind::Rule,
            Self::Shutdown { .. } => ErrorKind::Transient,
            Self::Task { source, .. } if source.is_cancelled() => ErrorKind::Transient,
            Self::Task { .. } => ErrorKind::Internal,
        }
    }

    /// The next cursor once key listing succeeded; `None` when the cursor was invalid or listing
    /// failed.
    pub fn next(&self) -> Option<ActivityPageNext<'_>> {
        match self {
            Self::InvalidCursor { .. } | Self::List { .. } => None,
            Self::CorruptMeta { next, .. }
            | Self::Kv { next, .. }
            | Self::Shutdown { next, .. }
            | Self::Task { next, .. } => Some(
                next.as_ref()
                    .map_or(ActivityPageNext::LastPage, ActivityPageNext::Cursor),
            ),
        }
    }
}

/// Error from an activity store mutation, scan, or checkpoint operation.
#[derive(Debug, thiserror::Error)]
pub enum ActivityStoreError {
    #[error(transparent)]
    Arithmetic(ActivityArithmeticError),
    #[error("activity record {PRIMARY}/{ACTIVITY_SECONDARY}/{id} is corrupt")]
    CorruptEntry {
        id: ActivityId,
        #[source]
        source: Box<CorruptRowError>,
    },
    #[error(
        "activity checkpoint {PRIMARY}/{ACTIVITY_META_SECONDARY}/{ACTIVITY_CHECKPOINT_KEY} is corrupt"
    )]
    CorruptMeta(#[source] Box<CorruptMetaError>),
    #[error("activity entry {id} violates persistence invariants")]
    InvalidEntry { id: ActivityId },
    #[error(transparent)]
    Kv(KvError),
    #[error("background activity index scan task failed")]
    ScanTask(#[source] tokio::task::JoinError),
}

struct Reader<'a> {
    bytes: &'a [u8],
    total_len: usize,
}

impl<'a> Reader<'a> {
    const fn consumed(&self) -> usize {
        self.total_len.saturating_sub(self.bytes.len())
    }

    fn read_u8(&mut self) -> Result<u8, ActivityDecodeError> {
        let (&byte, rest) = self
            .bytes
            .split_first()
            .ok_or(ActivityDecodeError::Truncated {
                len: self.total_len,
                min_len: self.consumed().saturating_add(1),
            })?;
        self.bytes = rest;
        Ok(byte)
    }

    fn read_bool(&mut self, field: ActivityTagField) -> Result<bool, ActivityDecodeError> {
        match self.read_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            tag => Err(ActivityDecodeError::InvalidTag { field, tag }),
        }
    }

    fn read_array<const N: usize>(&mut self) -> Result<[u8; N], ActivityDecodeError> {
        let (&chunk, rest) =
            self.bytes
                .split_first_chunk::<N>()
                .ok_or(ActivityDecodeError::Truncated {
                    len: self.total_len,
                    min_len: self.consumed().saturating_add(N),
                })?;
        self.bytes = rest;
        Ok(chunk)
    }

    fn read_u32(&mut self) -> Result<u32, ActivityDecodeError> {
        self.read_array::<4>().map(u32::from_be_bytes)
    }

    fn read_u64(&mut self) -> Result<u64, ActivityDecodeError> {
        self.read_array::<8>().map(u64::from_be_bytes)
    }

    fn read_u128(&mut self) -> Result<u128, ActivityDecodeError> {
        self.read_array::<16>().map(u128::from_be_bytes)
    }

    fn read_i128(&mut self) -> Result<i128, ActivityDecodeError> {
        self.read_array::<16>().map(i128::from_be_bytes)
    }

    fn read_slice(&mut self, len_u64: u64) -> Result<&'a [u8], ActivityDecodeError> {
        let len = usize::try_from(len_u64).map_err(|_| ActivityDecodeError::Truncated {
            len: self.total_len,
            min_len: usize::MAX,
        })?;
        let (head, rest) =
            self.bytes
                .split_at_checked(len)
                .ok_or(ActivityDecodeError::Truncated {
                    len: self.total_len,
                    min_len: self.consumed().saturating_add(len),
                })?;
        self.bytes = rest;
        Ok(head)
    }

    fn read_string(&mut self) -> Result<String, ActivityDecodeError> {
        let len = self.read_u64()?;
        let slice = self.read_slice(len)?;
        std::str::from_utf8(slice)
            .map(ToOwned::to_owned)
            .map_err(|_| ActivityDecodeError::NotUtf8)
    }

    fn read_option<T>(
        &mut self,
        field: ActivityTagField,
        decode: impl FnOnce(&mut Self) -> Result<T, ActivityDecodeError>,
    ) -> Result<Option<T>, ActivityDecodeError> {
        match self.read_u8()? {
            0 => Ok(None),
            1 => decode(self).map(Some),
            tag => Err(ActivityDecodeError::InvalidTag { field, tag }),
        }
    }

    fn read_msat(&mut self) -> Result<Msat, ActivityDecodeError> {
        self.read_u64().map(Msat)
    }

    fn read_txid(&mut self) -> Result<Txid, ActivityDecodeError> {
        self.read_array::<32>().map(Txid::from_byte_array)
    }

    fn finish(self) -> Result<(), ActivityDecodeError> {
        if self.bytes.is_empty() {
            Ok(())
        } else {
            Err(ActivityDecodeError::TrailingBytes {
                count: self.bytes.len(),
            })
        }
    }
}

fn push_bool(out: &mut Vec<u8>, value: bool) {
    out.push(u8::from(value));
}

fn push_option<T>(out: &mut Vec<u8>, value: Option<T>, encode: impl FnOnce(&mut Vec<u8>, T)) {
    match value {
        None => out.push(0),
        Some(inner) => {
            out.push(1);
            encode(out, inner);
        }
    }
}

fn push_string(out: &mut Vec<u8>, text: &str) {
    out.extend_from_slice(&(text.len() as u64).to_be_bytes());
    out.extend_from_slice(text.as_bytes());
}

fn encode_onchain_status(status: OnchainActivityStatus) -> u8 {
    match status {
        OnchainActivityStatus::Confirmed => 0,
        OnchainActivityStatus::Conflicted => 1,
        OnchainActivityStatus::Unconfirmed => 2,
    }
}

fn decode_onchain_status(
    reader: &mut Reader<'_>,
    field: ActivityTagField,
) -> Result<OnchainActivityStatus, ActivityDecodeError> {
    match reader.read_u8()? {
        0 => Ok(OnchainActivityStatus::Confirmed),
        1 => Ok(OnchainActivityStatus::Conflicted),
        2 => Ok(OnchainActivityStatus::Unconfirmed),
        tag => Err(ActivityDecodeError::InvalidTag { field, tag }),
    }
}

fn check_version(bytes: &[u8], known: u8) -> Result<(u8, Reader<'_>), ActivityDecodeError> {
    let (&version, rest) = bytes.split_first().ok_or(ActivityDecodeError::Empty)?;
    if version == 0 || version > known {
        return Err(ActivityDecodeError::UnsupportedVersion {
            found: version,
            known,
        });
    }
    let reader = Reader {
        bytes: rest,
        total_len: bytes.len(),
    };
    Ok((version, reader))
}

pub(crate) fn encode_activity_entry(entry: &ActivityEntry) -> Vec<u8> {
    let mut out = Vec::with_capacity(96);
    out.push(ACTIVITY_RECORD_VERSION);
    let kind_tag = match entry.kind {
        ActivityKind::AnchorBump { .. } => 0,
        ActivityKind::ChannelClose { .. } => 1,
        ActivityKind::LnReceive { .. } => 2,
        ActivityKind::LnSend { .. } => 3,
        ActivityKind::OnchainDeposit { .. } => 4,
        ActivityKind::OnchainSend { .. } => 5,
        ActivityKind::SpliceIn { .. } => 6,
        ActivityKind::Unattributed { .. } => 7,
    };
    out.push(kind_tag);
    out.extend_from_slice(&entry.created_at_secs.to_be_bytes());
    push_bool(&mut out, entry.finalized);
    encode_activity_kind(&mut out, &entry.kind);
    out
}

#[expect(clippy::too_many_lines, reason = "one arm per ActivityKind variant")]
fn encode_activity_kind(out: &mut Vec<u8>, kind: &ActivityKind) {
    match kind {
        ActivityKind::AnchorBump {
            channel_id,
            confirmations,
            fee,
            is_canonical,
            status,
            txid,
        } => encode_anchor_bump(
            out,
            *channel_id,
            *confirmations,
            *fee,
            *is_canonical,
            *status,
            *txid,
        ),
        ActivityKind::ChannelClose {
            channel_id,
            claimed,
            closing_type,
            fee,
            funding_txo,
            status,
            unlock_height,
        } => encode_channel_close(
            out,
            *channel_id,
            *claimed,
            *closing_type,
            *fee,
            *funding_txo,
            *status,
            *unlock_height,
        ),
        ActivityKind::LnReceive {
            amount,
            fee,
            payment_hash,
            payment_id,
        } => {
            out.extend_from_slice(&amount.0.to_be_bytes());
            out.extend_from_slice(&fee.0.to_be_bytes());
            out.extend_from_slice(&payment_hash.0);
            out.extend_from_slice(&payment_id.0);
        }
        ActivityKind::LnSend {
            amount,
            failure,
            fee,
            payment_hash,
            payment_id,
            status,
        } => encode_ln_send(
            out,
            *amount,
            *failure,
            *fee,
            *payment_hash,
            *payment_id,
            *status,
        ),
        ActivityKind::OnchainDeposit {
            amount,
            confirmations,
            in_balance,
            payment_id,
            status,
            txid,
        } => encode_onchain_deposit(
            out,
            *amount,
            *confirmations,
            *in_balance,
            *payment_id,
            *status,
            *txid,
        ),
        ActivityKind::OnchainSend {
            address,
            amount,
            confirmations,
            fee,
            id,
            is_canonical,
            returned_to_wallet,
            status,
            txid,
        } => encode_onchain_send(
            out,
            address,
            *amount,
            *confirmations,
            *fee,
            *id,
            *is_canonical,
            *returned_to_wallet,
            *status,
            *txid,
        ),
        ActivityKind::SpliceIn {
            added,
            confirmations,
            fee,
            status,
            txid,
            user_splice_id,
        } => encode_splice_in(
            out,
            *added,
            *confirmations,
            *fee,
            *status,
            *txid,
            *user_splice_id,
        ),
        ActivityKind::Unattributed { delta, episode } => {
            out.extend_from_slice(&delta.0.to_be_bytes());
            out.extend_from_slice(&episode.0.to_be_bytes());
        }
    }
}

fn encode_anchor_bump(
    out: &mut Vec<u8>,
    channel_id: Option<ChannelId>,
    confirmations: u32,
    fee: Option<Msat>,
    is_canonical: bool,
    status: OnchainActivityStatus,
    txid: Txid,
) {
    push_option(out, channel_id, |buf, id| {
        buf.extend_from_slice(&id.0);
    });
    out.extend_from_slice(&confirmations.to_be_bytes());
    push_option(out, fee, |buf, cost| {
        buf.extend_from_slice(&cost.0.to_be_bytes());
    });
    push_bool(out, is_canonical);
    out.push(encode_onchain_status(status));
    out.extend_from_slice(txid.as_byte_array());
}

fn encode_onchain_deposit(
    out: &mut Vec<u8>,
    amount: Msat,
    confirmations: u32,
    in_balance: bool,
    payment_id: PaymentId,
    status: OnchainActivityStatus,
    txid: Txid,
) {
    out.extend_from_slice(&amount.0.to_be_bytes());
    out.extend_from_slice(&confirmations.to_be_bytes());
    push_bool(out, in_balance);
    out.extend_from_slice(&payment_id.0);
    out.push(encode_onchain_status(status));
    out.extend_from_slice(txid.as_byte_array());
}

fn encode_splice_in(
    out: &mut Vec<u8>,
    added: Msat,
    confirmations: u32,
    fee: Msat,
    status: SpliceInActivityStatus,
    txid: Option<Txid>,
    user_splice_id: UserSpliceId,
) {
    out.extend_from_slice(&added.0.to_be_bytes());
    out.extend_from_slice(&confirmations.to_be_bytes());
    out.extend_from_slice(&fee.0.to_be_bytes());
    out.push(match status {
        SpliceInActivityStatus::Confirmed => 0,
        SpliceInActivityStatus::Conflicted => 1,
        SpliceInActivityStatus::Failed => 2,
        SpliceInActivityStatus::Unconfirmed => 3,
    });
    push_option(out, txid, |buf, txid| {
        buf.extend_from_slice(txid.as_byte_array());
    });
    out.extend_from_slice(&user_splice_id.0.to_be_bytes());
}

fn encode_ln_send(
    out: &mut Vec<u8>,
    amount: Msat,
    failure: Option<SendFailure>,
    fee: Option<Msat>,
    payment_hash: Option<PaymentHash>,
    payment_id: PaymentId,
    status: LnSendActivityStatus,
) {
    out.extend_from_slice(&amount.0.to_be_bytes());
    push_option(out, failure, |buf, reason| {
        push_string(buf, reason.code());
    });
    push_option(out, fee, |buf, cost| {
        buf.extend_from_slice(&cost.0.to_be_bytes());
    });
    push_option(out, payment_hash, |buf, hash| {
        buf.extend_from_slice(&hash.0);
    });
    out.extend_from_slice(&payment_id.0);
    out.push(match status {
        LnSendActivityStatus::Failed => 0,
        LnSendActivityStatus::Pending => 1,
        LnSendActivityStatus::Settled => 2,
    });
}

#[expect(
    clippy::too_many_arguments,
    reason = "mirrors the ChannelClose variant fields directly"
)]
fn encode_channel_close(
    out: &mut Vec<u8>,
    channel_id: ChannelId,
    claimed: SignedMsat,
    closing_type: ClosingType,
    fee: Option<Msat>,
    funding_txo: Option<OutPoint>,
    status: CloseActivityStatus,
    unlock_height: Option<u32>,
) {
    out.extend_from_slice(&channel_id.0);
    out.extend_from_slice(&claimed.0.to_be_bytes());
    match closing_type {
        ClosingType::Cooperative { channel_balance } => {
            out.push(0);
            push_option(out, channel_balance, |buf, balance| {
                buf.extend_from_slice(&balance.0.to_be_bytes());
            });
        }
        ClosingType::LocalForce => out.push(1),
        ClosingType::Other => out.push(2),
        ClosingType::RemoteForce => out.push(3),
        ClosingType::Revoked => out.push(4),
    }
    push_option(out, fee, |buf, cost| {
        buf.extend_from_slice(&cost.0.to_be_bytes());
    });
    push_option(out, funding_txo, |buf, outpoint| {
        buf.extend_from_slice(outpoint.txid.as_byte_array());
        buf.extend_from_slice(&outpoint.vout.to_be_bytes());
    });
    out.push(match status {
        CloseActivityStatus::Closing => 0,
        CloseActivityStatus::Settled => 1,
    });
    push_option(out, unlock_height, |buf, height| {
        buf.extend_from_slice(&height.to_be_bytes());
    });
}

#[expect(
    clippy::too_many_arguments,
    reason = "mirrors the OnchainSend variant fields directly"
)]
fn encode_onchain_send(
    out: &mut Vec<u8>,
    address: &str,
    amount: Option<Msat>,
    confirmations: u32,
    fee: Option<Msat>,
    id: OnchainSendId,
    is_canonical: bool,
    returned_to_wallet: Msat,
    status: OnchainSendActivityStatus,
    txid: Option<Txid>,
) {
    push_string(out, address);
    push_option(out, amount, |buf, value| {
        buf.extend_from_slice(&value.0.to_be_bytes());
    });
    out.extend_from_slice(&confirmations.to_be_bytes());
    push_option(out, fee, |buf, cost| {
        buf.extend_from_slice(&cost.0.to_be_bytes());
    });
    out.extend_from_slice(&id.0);
    push_bool(out, is_canonical);
    out.extend_from_slice(&returned_to_wallet.0.to_be_bytes());
    out.push(match status {
        OnchainSendActivityStatus::Confirmed => 0,
        OnchainSendActivityStatus::Confirming => 1,
        OnchainSendActivityStatus::Conflicted => 2,
        OnchainSendActivityStatus::Failed => 3,
        OnchainSendActivityStatus::Negotiating => 4,
    });
    push_option(out, txid, |buf, txid| {
        buf.extend_from_slice(txid.as_byte_array());
    });
}

fn decode_channel_close(reader: &mut Reader<'_>) -> Result<ActivityKind, ActivityDecodeError> {
    let channel_id = ChannelId(reader.read_array::<32>()?);
    let claimed = SignedMsat(reader.read_i128()?);
    let closing_type = match reader.read_u8()? {
        0 => ClosingType::Cooperative {
            channel_balance: reader
                .read_option(ActivityTagField::ChannelBalanceOption, Reader::read_msat)?,
        },
        1 => ClosingType::LocalForce,
        2 => ClosingType::Other,
        3 => ClosingType::RemoteForce,
        4 => ClosingType::Revoked,
        tag => {
            return Err(ActivityDecodeError::InvalidTag {
                field: ActivityTagField::ClosingType,
                tag,
            });
        }
    };
    let fee = reader.read_option(ActivityTagField::FeeOption, Reader::read_msat)?;
    let funding_txo = reader.read_option(ActivityTagField::FundingTxoOption, |r| {
        Ok(OutPoint {
            txid: r.read_txid()?,
            vout: r.read_u32()?,
        })
    })?;
    let status = match reader.read_u8()? {
        0 => CloseActivityStatus::Closing,
        1 => CloseActivityStatus::Settled,
        tag => {
            return Err(ActivityDecodeError::InvalidTag {
                field: ActivityTagField::CloseStatus,
                tag,
            });
        }
    };
    let unlock_height =
        reader.read_option(ActivityTagField::UnlockHeightOption, Reader::read_u32)?;
    Ok(ActivityKind::ChannelClose {
        channel_id,
        claimed,
        closing_type,
        fee,
        funding_txo,
        status,
        unlock_height,
    })
}

fn decode_onchain_send(reader: &mut Reader<'_>) -> Result<ActivityKind, ActivityDecodeError> {
    let address = reader.read_string()?;
    let amount = reader.read_option(ActivityTagField::OnchainAmountOption, Reader::read_msat)?;
    let confirmations = reader.read_u32()?;
    let fee = reader.read_option(ActivityTagField::FeeOption, Reader::read_msat)?;
    let id = OnchainSendId(reader.read_array::<32>()?);
    let is_canonical = reader.read_bool(ActivityTagField::IsCanonical)?;
    let returned_to_wallet = reader.read_msat()?;
    let status = match reader.read_u8()? {
        0 => OnchainSendActivityStatus::Confirmed,
        1 => OnchainSendActivityStatus::Confirming,
        2 => OnchainSendActivityStatus::Conflicted,
        3 => OnchainSendActivityStatus::Failed,
        4 => OnchainSendActivityStatus::Negotiating,
        tag => {
            return Err(ActivityDecodeError::InvalidTag {
                field: ActivityTagField::OnchainSendStatus,
                tag,
            });
        }
    };
    let txid = reader.read_option(ActivityTagField::TxidOption, Reader::read_txid)?;
    Ok(ActivityKind::OnchainSend {
        address,
        amount,
        confirmations,
        fee,
        id,
        is_canonical,
        returned_to_wallet,
        status,
        txid,
    })
}

fn decode_ln_send(
    version: u8,
    reader: &mut Reader<'_>,
) -> Result<ActivityKind, ActivityDecodeError> {
    let amount = reader.read_msat()?;
    let failure = reader.read_option(ActivityTagField::FailureOption, |r| {
        let code = r.read_string()?;
        code.parse::<SendFailure>()
            .map_err(ActivityDecodeError::UnknownSendFailure)
    })?;
    let fee = reader.read_option(ActivityTagField::FeeOption, Reader::read_msat)?;
    let (payment_hash, payment_id) = if version == 1 {
        // Version 1 kept only the hash, which was also the id of every send it could record.
        let bytes = reader.read_array::<32>()?;
        (Some(PaymentHash(bytes)), PaymentId(bytes))
    } else {
        let hash = reader.read_option(ActivityTagField::PaymentHashOption, |r| {
            r.read_array::<32>().map(PaymentHash)
        })?;
        (hash, PaymentId(reader.read_array::<32>()?))
    };
    let status = match reader.read_u8()? {
        0 => LnSendActivityStatus::Failed,
        1 => LnSendActivityStatus::Pending,
        2 => LnSendActivityStatus::Settled,
        tag => {
            return Err(ActivityDecodeError::InvalidTag {
                field: ActivityTagField::LnSendStatus,
                tag,
            });
        }
    };
    Ok(ActivityKind::LnSend {
        amount,
        failure,
        fee,
        payment_hash,
        payment_id,
        status,
    })
}

fn decode_splice_in(reader: &mut Reader<'_>) -> Result<ActivityKind, ActivityDecodeError> {
    Ok(ActivityKind::SpliceIn {
        added: reader.read_msat()?,
        confirmations: reader.read_u32()?,
        fee: reader.read_msat()?,
        status: match reader.read_u8()? {
            0 => SpliceInActivityStatus::Confirmed,
            1 => SpliceInActivityStatus::Conflicted,
            2 => SpliceInActivityStatus::Failed,
            3 => SpliceInActivityStatus::Unconfirmed,
            tag => {
                return Err(ActivityDecodeError::InvalidTag {
                    field: ActivityTagField::SpliceInStatus,
                    tag,
                });
            }
        },
        txid: reader.read_option(ActivityTagField::TxidOption, Reader::read_txid)?,
        user_splice_id: UserSpliceId(reader.read_u128()?),
    })
}

/// Strictly decodes an [`ActivityEntry`] of any version up to this build's, checking its key and invariants.
pub(crate) fn decode_activity_entry(
    expected_id: ActivityId,
    bytes: &[u8],
) -> Result<ActivityEntry, ActivityDecodeError> {
    let (version, mut reader) = check_version(bytes, ACTIVITY_RECORD_VERSION)?;
    let kind_tag = reader.read_u8()?;
    let created_at_secs = reader.read_u64()?;
    let finalized = reader.read_bool(ActivityTagField::Finalized)?;
    let kind = match kind_tag {
        0 => ActivityKind::AnchorBump {
            channel_id: reader.read_option(ActivityTagField::ChannelIdOption, |r| {
                r.read_array::<32>().map(ChannelId)
            })?,
            confirmations: reader.read_u32()?,
            fee: reader.read_option(ActivityTagField::FeeOption, Reader::read_msat)?,
            is_canonical: reader.read_bool(ActivityTagField::IsCanonical)?,
            status: decode_onchain_status(&mut reader, ActivityTagField::AnchorStatus)?,
            txid: reader.read_txid()?,
        },
        1 => decode_channel_close(&mut reader)?,
        2 => ActivityKind::LnReceive {
            amount: reader.read_msat()?,
            fee: reader.read_msat()?,
            payment_hash: PaymentHash(reader.read_array::<32>()?),
            payment_id: PaymentId(reader.read_array::<32>()?),
        },
        3 => decode_ln_send(version, &mut reader)?,
        4 => ActivityKind::OnchainDeposit {
            amount: reader.read_msat()?,
            confirmations: reader.read_u32()?,
            in_balance: reader.read_bool(ActivityTagField::InBalance)?,
            payment_id: PaymentId(reader.read_array::<32>()?),
            status: decode_onchain_status(&mut reader, ActivityTagField::DepositStatus)?,
            txid: reader.read_txid()?,
        },
        5 => decode_onchain_send(&mut reader)?,
        6 => decode_splice_in(&mut reader)?,
        7 => ActivityKind::Unattributed {
            delta: SignedMsat(reader.read_i128()?),
            episode: UnattributedId(reader.read_u64()?),
        },
        tag => {
            return Err(ActivityDecodeError::InvalidTag {
                field: ActivityTagField::Kind,
                tag,
            });
        }
    };
    reader.finish()?;
    let entry = ActivityEntry {
        created_at_secs,
        finalized,
        kind,
    };
    let recorded = entry.id();
    if recorded != expected_id {
        return Err(ActivityDecodeError::MismatchedId {
            expected: expected_id,
            recorded,
        });
    }
    if entry.finalized && matches!(entry.status(), ActivityStatus::Pending) {
        return Err(ActivityDecodeError::FinalizedPending { id: recorded });
    }
    Ok(entry)
}

pub(crate) fn encode_activity_meta(meta: &ActivityMeta) -> Vec<u8> {
    let mut out = Vec::with_capacity(58 + meta.pending_delete.len().saturating_mul(92));
    out.push(ACTIVITY_META_VERSION);
    push_option(&mut out, meta.opening_balance, |buf, balance| {
        buf.extend_from_slice(&balance.0.to_be_bytes());
    });
    out.extend_from_slice(&meta.checkpoint_balance.0.to_be_bytes());
    out.extend_from_slice(&meta.checkpoint_count.to_be_bytes());
    out.extend_from_slice(&meta.updated_at_secs.to_be_bytes());
    out.extend_from_slice(&(meta.pending_delete.len() as u64).to_be_bytes());
    for (id, delta) in &meta.pending_delete {
        push_string(&mut out, &id.to_string());
        out.extend_from_slice(&delta.0.to_be_bytes());
    }
    out
}

/// Strictly decodes a version 1 [`ActivityMeta`].
pub(crate) fn decode_activity_meta(bytes: &[u8]) -> Result<ActivityMeta, ActivityDecodeError> {
    let (_, mut reader) = check_version(bytes, ACTIVITY_META_VERSION)?;
    let opening_balance = reader.read_option(ActivityTagField::OpeningBalanceOption, |r| {
        r.read_i128().map(SignedMsat)
    })?;
    let checkpoint_balance = SignedMsat(reader.read_i128()?);
    let checkpoint_count = reader.read_u64()?;
    let updated_at_secs = reader.read_u64()?;
    let count_u64 = reader.read_u64()?;
    let count = usize::try_from(count_u64).map_err(|_| ActivityDecodeError::Truncated {
        len: reader.total_len,
        min_len: usize::MAX,
    })?;
    let mut pending_delete = BTreeMap::new();
    for _ in 0..count {
        let key = reader.read_string()?;
        let id = key
            .parse::<ActivityId>()
            .map_err(ActivityDecodeError::InvalidActivityId)?;
        let delta = SignedMsat(reader.read_i128()?);
        if pending_delete.insert(id, delta).is_some() {
            return Err(ActivityDecodeError::DuplicatePendingDelete { id });
        }
    }
    reader.finish()?;
    if (pending_delete.len() as u64) > checkpoint_count {
        return Err(ActivityDecodeError::PendingDeleteExceedsCheckpointCount {
            checkpoint_count,
            pending_count: pending_delete.len(),
        });
    }
    Ok(ActivityMeta {
        opening_balance,
        checkpoint_balance,
        checkpoint_count,
        updated_at_secs,
        pending_delete,
    })
}

fn is_settled_bucket(entry: &ActivityEntry) -> bool {
    entry.finalized
        || matches!(
            entry.kind,
            ActivityKind::LnSend {
                status: LnSendActivityStatus::Failed,
                ..
            }
        )
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct IndexedEntry {
    delta: Priced,
    entry: ActivityEntry,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct ActivityIndex {
    corrupt_rows_present: bool,
    entries: HashMap<ActivityId, IndexedEntry>,
    live: BTreeMap<ActivityId, ActivityEntry>,
    order: VecDeque<ActivityId>,
    settled_sum: SignedMsat,
    unattributed: BTreeSet<UnattributedId>,
    unpriced: BTreeSet<ActivityId>,
}

impl ActivityIndex {
    fn apply_upsert(&mut self, indexed: IndexedEntry) -> Result<(), ActivityArithmeticError> {
        let id = indexed.entry.id();
        let old_entry = self.entries.get(&id);
        let old_settled_delta = match old_entry {
            Some(prev) if is_settled_bucket(&prev.entry) => match prev.delta {
                Priced::Known(delta) => delta,
                Priced::Unknown => SignedMsat::ZERO,
            },
            _ => SignedMsat::ZERO,
        };
        let new_settled_delta = if is_settled_bucket(&indexed.entry) {
            match indexed.delta {
                Priced::Known(delta) => delta,
                Priced::Unknown => SignedMsat::ZERO,
            }
        } else {
            SignedMsat::ZERO
        };
        let adjustment = settled_delta_adjustment(old_settled_delta, new_settled_delta)?;
        let next_settled_sum = self.settled_sum.checked_add(adjustment).ok_or(
            ActivityArithmeticError::SignedOverflow {
                lhs: self.settled_sum,
                operation: tender_core::activity::ArithmeticOp::SettledDeltaAdjustment,
                rhs: adjustment,
            },
        )?;
        self.settled_sum = next_settled_sum;

        if old_entry.is_none() {
            self.order.push_back(id);
        }
        if is_settled_bucket(&indexed.entry) {
            self.live.remove(&id);
        } else {
            self.live.insert(id, indexed.entry.clone());
        }
        match indexed.delta {
            Priced::Known(_) => {
                self.unpriced.remove(&id);
            }
            Priced::Unknown => {
                self.unpriced.insert(id);
            }
        }
        if let ActivityKind::Unattributed { episode, .. } = indexed.entry.kind {
            self.unattributed.insert(episode);
        }
        self.entries.insert(id, indexed);
        Ok(())
    }

    fn apply_phase1_prune(
        &mut self,
        folded_ids: &[ActivityId],
        folded_delta: SignedMsat,
    ) -> Result<(), ActivityArithmeticError> {
        let next_settled_sum =
            apply_checkpoint_phase1_to_settled_sum(self.settled_sum, folded_delta)?;
        self.settled_sum = next_settled_sum;
        let pruned: BTreeSet<ActivityId> = folded_ids.iter().copied().collect();
        self.order.retain(|id| !pruned.contains(id));
        for id in folded_ids {
            self.entries.remove(id);
            self.live.remove(id);
            self.unpriced.remove(id);
            if let ActivityId::Unattributed(episode) = id {
                self.unattributed.remove(episode);
            }
        }
        Ok(())
    }

    fn entries_oldest_first(&self) -> Vec<ActivityEntry> {
        self.order
            .iter()
            .filter_map(|id| self.entries.get(id).map(|indexed| indexed.entry.clone()))
            .collect()
    }

    fn total_entries_sum(&self) -> Result<Option<SignedMsat>, ActivityArithmeticError> {
        if !self.unpriced.is_empty() {
            return Ok(None);
        }
        let mut sum = self.settled_sum;
        for entry in self.live.values() {
            match entry.net_delta()? {
                Priced::Known(delta) => {
                    sum =
                        sum.checked_add(delta)
                            .ok_or(ActivityArithmeticError::SignedOverflow {
                                lhs: sum,
                                operation: tender_core::activity::ArithmeticOp::EntriesDeltaSum,
                                rhs: delta,
                            })?;
                }
                Priced::Unknown => return Ok(None),
            }
        }
        Ok(Some(sum))
    }
}

#[derive(Clone, Debug)]
enum PendingIndexUpdate {
    Deleted,
    Upsert { entry: IndexedEntry, seq: u64 },
}

enum ScanState {
    Building {
        corrupt_rows_present: bool,
        next_seq: u64,
        pending_updates: BTreeMap<ActivityId, PendingIndexUpdate>,
    },
    Ready(ActivityIndex),
}

impl Default for ScanState {
    fn default() -> Self {
        Self::Building {
            corrupt_rows_present: false,
            next_seq: 0,
            pending_updates: BTreeMap::new(),
        }
    }
}

#[derive(Default)]
enum MetaCache {
    Corrupt,
    Loaded(ActivityMeta),
    #[default]
    Unloaded,
}

#[derive(Default)]
struct WriterState {
    last_emitted_unattributed: Option<UnattributedId>,
    meta: MetaCache,
    scan: ScanState,
    scan_generation: u64,
}

impl WriterState {
    fn mark_corrupt(&mut self) {
        match &mut self.scan {
            ScanState::Building {
                corrupt_rows_present,
                ..
            }
            | ScanState::Ready(ActivityIndex {
                corrupt_rows_present,
                ..
            }) => *corrupt_rows_present = true,
        }
    }

    fn invalidate_index(&mut self) {
        self.scan_generation = self.scan_generation.wrapping_add(1);
        match &mut self.scan {
            ScanState::Building {
                next_seq,
                pending_updates,
                ..
            } => {
                *next_seq = 0;
                pending_updates.clear();
            }
            ScanState::Ready(index) => {
                self.scan = ScanState::Building {
                    corrupt_rows_present: index.corrupt_rows_present,
                    next_seq: 0,
                    pending_updates: BTreeMap::new(),
                };
            }
        }
    }

    fn invalidate_meta_and_index(&mut self) {
        self.meta = MetaCache::Unloaded;
        self.invalidate_index();
    }

    fn record_upsert(&mut self, indexed: IndexedEntry) -> Result<(), ActivityArithmeticError> {
        match &mut self.scan {
            ScanState::Building {
                next_seq,
                pending_updates,
                ..
            } => {
                let seq = *next_seq;
                *next_seq = next_seq.saturating_add(1);
                pending_updates.insert(
                    indexed.entry.id(),
                    PendingIndexUpdate::Upsert {
                        entry: indexed,
                        seq,
                    },
                );
                Ok(())
            }
            ScanState::Ready(index) => index.apply_upsert(indexed),
        }
    }

    fn record_delete_if_building(&mut self, id: ActivityId) {
        if let ScanState::Building {
            pending_updates, ..
        } = &mut self.scan
        {
            pending_updates.insert(id, PendingIndexUpdate::Deleted);
        }
    }
}

struct MetaWriteGuard<'a> {
    committed: bool,
    state: &'a mut WriterState,
}

impl Drop for MetaWriteGuard<'_> {
    fn drop(&mut self) {
        if !self.committed {
            self.state.invalidate_meta_and_index();
        }
    }
}

struct RowWriteGuard<'a> {
    disarmed: bool,
    state: &'a mut WriterState,
}

impl Drop for RowWriteGuard<'_> {
    fn drop(&mut self) {
        if !self.disarmed {
            self.state.invalidate_index();
        }
    }
}

/// Confirmed closing, claim, or sweep transaction attached to a channel close entry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct AttachedCloseTx {
    pub(crate) claimed: SignedMsat,
    pub(crate) fee: Option<Msat>,
    pub(crate) is_coop_close: bool,
}

/// Persisted attached-tx metadata for one closed channel in `tender/activity_meta/close_txs_<id>`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct ChannelCloseTxs {
    pub(crate) close_txid: Option<Txid>,
    pub(crate) settled_at_height: Option<u32>,
    pub(crate) txs: BTreeMap<Txid, AttachedCloseTx>,
}

fn close_txs_key(channel_id: ChannelId) -> String {
    format!("close_txs_{}", payment_hash_key(PaymentHash(channel_id.0)))
}

#[cfg(test)]
pub(crate) fn close_txs_key_for_test(channel_id: ChannelId) -> String {
    close_txs_key(channel_id)
}

fn encode_channel_close_txs(close_txs: &ChannelCloseTxs) -> Vec<u8> {
    let mut out = Vec::with_capacity(47 + close_txs.txs.len().saturating_mul(58));
    out.push(ACTIVITY_META_VERSION);
    push_option(&mut out, close_txs.close_txid, |buf, txid| {
        buf.extend_from_slice(txid.as_byte_array());
    });
    push_option(&mut out, close_txs.settled_at_height, |buf, height| {
        buf.extend_from_slice(&height.to_be_bytes());
    });
    out.extend_from_slice(&(close_txs.txs.len() as u64).to_be_bytes());
    for (txid, attached) in &close_txs.txs {
        out.extend_from_slice(txid.as_byte_array());
        out.extend_from_slice(&attached.claimed.0.to_be_bytes());
        push_option(&mut out, attached.fee, |buf, fee| {
            buf.extend_from_slice(&fee.0.to_be_bytes());
        });
        push_bool(&mut out, attached.is_coop_close);
    }
    out
}

fn decode_channel_close_txs(bytes: &[u8]) -> Result<ChannelCloseTxs, ActivityDecodeError> {
    let (_, mut reader) = check_version(bytes, ACTIVITY_META_VERSION)?;
    let close_txid = reader.read_option(ActivityTagField::TxidOption, Reader::read_txid)?;
    let settled_at_height =
        reader.read_option(ActivityTagField::SettledAtHeightOption, Reader::read_u32)?;
    let count_u64 = reader.read_u64()?;
    let count = usize::try_from(count_u64).map_err(|_| ActivityDecodeError::Truncated {
        len: reader.total_len,
        min_len: usize::MAX,
    })?;
    let mut txs = BTreeMap::new();
    for _ in 0..count {
        let txid = reader.read_txid()?;
        let claimed = SignedMsat(reader.read_i128()?);
        let fee = reader.read_option(ActivityTagField::FeeOption, Reader::read_msat)?;
        let is_coop_close = reader.read_bool(ActivityTagField::IsCoopClose)?;
        if txs
            .insert(
                txid,
                AttachedCloseTx {
                    claimed,
                    fee,
                    is_coop_close,
                },
            )
            .is_some()
        {
            return Err(ActivityDecodeError::DuplicateCloseTx { txid });
        }
    }
    reader.finish()?;
    Ok(ChannelCloseTxs {
        close_txid,
        settled_at_height,
        txs,
    })
}

/// Inputs for settled-snapshot reconciliation under the activity writer lock.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "one flag per settled-snapshot gate condition"
)]
pub(crate) struct SettledReconcileSnapshot {
    pub(crate) balance_uncounted: bool,
    pub(crate) has_blocking_pending_part: bool,
    pub(crate) has_negotiating_onchain_send: bool,
    pub(crate) has_pending_outbound_htlcs: bool,
    pub(crate) lightning_synced_secs: Option<u64>,
    pub(crate) now_secs: u64,
    pub(crate) onchain_synced_secs: Option<u64>,
    pub(crate) settled_balance: Msat,
    pub(crate) wallet_started_at_secs: u64,
}

/// Outcome of one writer-lock-serialized settled-snapshot reconciliation pass.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SettledReconcileResult {
    AwaitingConfirmation(PendingCandidate),
    Balanced,
    CoalescedUnattributed {
        delta_adjustment: SignedMsat,
        id: UnattributedId,
    },
    EmittedUnattributed {
        delta: SignedMsat,
        id: UnattributedId,
    },
    GateNotSettled,
    OpeningBalanceSet(SignedMsat),
    PendingDelete,
    ScanPending,
    SeedFailed,
    Suspended(ReconcileSuspendReason),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PreCommitActivityFailure {
    /// Transient pre-commit activity KV read error aborts before committing `extra_ops`.
    AbortBatch,
    /// Pre-commit activity KV read error logs a warning and commits `extra_ops` alone.
    CommitExtraOpsOnly,
}

/// Static policy that always falls back to committing `extra_ops` alone on activity defects, so
/// callers only observe [`KvError`] from the batch write itself.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct CommitExtraOpsOnly;

/// Policy controlling how `modify_entry_with_extra_ops` handles activity-side errors.
pub(crate) trait PreCommitPolicy {
    type Error;

    fn batch_write_err(err: KvError) -> Self::Error;

    fn on_pre_commit_error(
        &self,
        err: ActivityStoreError,
        id: ActivityId,
        context: &str,
    ) -> Result<(), Self::Error>;

    fn on_empty_extra_write_error(&self, err: KvError, id: ActivityId) -> Result<(), Self::Error>;

    fn on_post_commit_arith_error(
        &self,
        err: ActivityArithmeticError,
        id: ActivityId,
        has_extra: bool,
    ) -> Result<(), Self::Error>;
}

impl PreCommitPolicy for CommitExtraOpsOnly {
    type Error = KvError;

    fn batch_write_err(err: KvError) -> Self::Error {
        err
    }

    fn on_pre_commit_error(
        &self,
        err: ActivityStoreError,
        id: ActivityId,
        context: &str,
    ) -> Result<(), Self::Error> {
        log::warn!("{context} {id}: {err}");
        Ok(())
    }

    fn on_empty_extra_write_error(&self, err: KvError, id: ActivityId) -> Result<(), Self::Error> {
        log::warn!("writing activity entry {id}: {err}");
        Ok(())
    }

    fn on_post_commit_arith_error(
        &self,
        err: ActivityArithmeticError,
        id: ActivityId,
        _has_extra: bool,
    ) -> Result<(), Self::Error> {
        log::warn!("invalidating activity index after post-commit arithmetic error on {id}: {err}");
        Ok(())
    }
}

impl PreCommitPolicy for PreCommitActivityFailure {
    type Error = ModifyBatchError;

    fn batch_write_err(err: KvError) -> Self::Error {
        ModifyBatchError::BatchWrite(err)
    }

    fn on_pre_commit_error(
        &self,
        err: ActivityStoreError,
        id: ActivityId,
        context: &str,
    ) -> Result<(), Self::Error> {
        match self {
            Self::AbortBatch => Err(ModifyBatchError::Activity(err)),
            Self::CommitExtraOpsOnly => {
                log::warn!("{context} {id}: {err}");
                Ok(())
            }
        }
    }

    fn on_empty_extra_write_error(&self, err: KvError, id: ActivityId) -> Result<(), Self::Error> {
        match self {
            Self::AbortBatch => Err(ModifyBatchError::Activity(ActivityStoreError::Kv(err))),
            Self::CommitExtraOpsOnly => {
                log::warn!("writing activity entry {id}: {err}");
                Ok(())
            }
        }
    }

    fn on_post_commit_arith_error(
        &self,
        err: ActivityArithmeticError,
        id: ActivityId,
        has_extra: bool,
    ) -> Result<(), Self::Error> {
        if has_extra || matches!(self, Self::CommitExtraOpsOnly) {
            log::warn!(
                "invalidating activity index after post-commit arithmetic error on {id}: {err}"
            );
            Ok(())
        } else {
            Err(ModifyBatchError::Activity(ActivityStoreError::Arithmetic(
                err,
            )))
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ModifyBatchError {
    #[error(transparent)]
    Activity(ActivityStoreError),
    #[error(transparent)]
    BatchWrite(KvError),
}

#[derive(Debug)]
pub(crate) enum ModifyOutcome {
    PassedOverCorrupt {
        #[cfg_attr(not(test), expect(dead_code, reason = "inspected by store tests"))]
        id: ActivityId,
        #[cfg_attr(not(test), expect(dead_code, reason = "inspected by store tests"))]
        source: CorruptRowError,
    },
    Unchanged,
    Written,
}

pub(crate) type UpsertOutcome = ModifyOutcome;

/// Outcome of resuming an interrupted Phase 2 delete pass.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ResumeOutcome {
    Deleted { count: usize },
    Idle,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CheckpointStepOutcome {
    NoOp,
    Pruned {
        folded_count: usize,
        folded_delta: SignedMsat,
    },
    ResumedDelete {
        deleted: usize,
    },
    SuspendedScanPending,
}

/// Outcome of summing net deltas across the in-memory `ActivityIndex`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum EntriesSum {
    Known(SignedMsat),
    Overflow(ActivityArithmeticError),
    PendingScan,
    Unpriced,
}

/// Snapshot of the in-memory `ActivityIndex` and cached checkpoint metadata.
#[expect(
    clippy::struct_excessive_bools,
    reason = "one flag per snapshot readiness or corruption condition"
)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct IndexSnapshot {
    pub(crate) corrupt_meta: bool,
    pub(crate) corrupt_rows_present: bool,
    pub(crate) entry_count: usize,
    pub(crate) index_ready: bool,
    pub(crate) live_count: usize,
    pub(crate) meta: Option<ActivityMeta>,
    pub(crate) newest_unattributed: Option<UnattributedId>,
    pub(crate) order: Vec<ActivityId>,
    pub(crate) settled_sum: SignedMsat,
    pub(crate) total_entries_sum: EntriesSum,
    pub(crate) unattributed_count: usize,
    pub(crate) unpriced_present: bool,
}

struct ScanGuard(Arc<AtomicBool>);

impl Drop for ScanGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Persistence, background index builder, and crash-safe checkpoint driver for
/// `tender/activity` and `tender/activity_meta`.
#[derive(Clone)]
pub(crate) struct ActivityStore {
    kv: KvStore,
    /// Taken before `writer`, never under it.
    ln_send_lock: Arc<Mutex<()>>,
    scan_in_flight: Arc<AtomicBool>,
    writer: Arc<Mutex<WriterState>>,
}

impl ActivityStore {
    pub(crate) fn new(kv: KvStore) -> Self {
        Self {
            kv,
            ln_send_lock: Arc::default(),
            scan_in_flight: Arc::new(AtomicBool::new(false)),
            writer: Arc::new(Mutex::new(WriterState::default())),
        }
    }

    /// Held from the read of a send's payment record to the `ls_` write that follows from it.
    pub(crate) async fn lock_ln_send(&self) -> OwnedMutexGuard<()> {
        Arc::clone(&self.ln_send_lock).lock_owned().await
    }

    pub(crate) async fn read_meta(&self) -> Result<ActivityMeta, ActivityStoreError> {
        read_meta_raw(&self.kv).await.map_err(|err| match err {
            MetaReadError::Corrupt(source) => ActivityStoreError::CorruptMeta(Box::new(source)),
            MetaReadError::Kv(source) => ActivityStoreError::Kv(source),
        })
    }

    pub(crate) async fn read_entry(
        &self,
        id: ActivityId,
    ) -> Result<Option<ActivityEntry>, ActivityStoreError> {
        let key = id.to_string();
        let corrupt = |source| ActivityStoreError::CorruptEntry {
            id,
            source: Box::new(source),
        };
        let bytes = match self
            .kv
            .read_optional(PRIMARY, ACTIVITY_SECONDARY, &key)
            .await
        {
            Ok(None) => return Ok(None),
            Ok(Some(bytes)) => bytes,
            Err(source) => {
                let unreadable = source.kind() == io::ErrorKind::InvalidData;
                let error = kv_io(
                    KvOperation::Read {
                        primary: PRIMARY.to_string(),
                        secondary: ACTIVITY_SECONDARY.to_string(),
                        key,
                    },
                    source,
                );
                return Err(if unreadable {
                    corrupt(CorruptRowError::UnreadableValue(error))
                } else {
                    ActivityStoreError::Kv(error)
                });
            }
        };
        decode_activity_entry(id, &bytes)
            .map(Some)
            .map_err(|source| corrupt(CorruptRowError::Decode(source)))
    }

    pub(crate) async fn upsert_entry(
        &self,
        entry: ActivityEntry,
    ) -> Result<UpsertOutcome, ActivityStoreError> {
        self.modify_entry(entry.id(), |_| Some(entry)).await
    }

    /// Reads the existing entry under the writer lock, passes it to `f`, and persists the result.
    ///
    /// Corrupt existing rows are passed over untouched with `corrupt_rows_present = true`.
    /// Corrupt checkpoint metadata skips checkpoint updates without overwriting it while still
    /// writing the activity row.
    pub(crate) async fn modify_entry<F>(
        &self,
        id: ActivityId,
        f: F,
    ) -> Result<ModifyOutcome, ActivityStoreError>
    where
        F: FnOnce(Option<ActivityEntry>) -> Option<ActivityEntry>,
    {
        self.modify_entry_with_extra_ops(id, Vec::new(), PreCommitActivityFailure::AbortBatch, f)
            .await
            .map_err(|err| match err {
                ModifyBatchError::Activity(source) => source,
                ModifyBatchError::BatchWrite(source) => ActivityStoreError::Kv(source),
            })
    }

    /// Reads the existing entry under the writer lock, runs `f`, and atomically commits
    /// `extra_ops`, any checkpoint unpend update, and the resulting activity row in one batch.
    #[expect(
        clippy::too_many_lines,
        reason = "keeps pre-commit failure handling, checkpoint unpending, and guarded batch commit together"
    )]
    pub(crate) async fn modify_entry_with_extra_ops<P, F>(
        &self,
        id: ActivityId,
        extra_ops: Vec<BatchOp>,
        on_pre_commit_kv_error: P,
        f: F,
    ) -> Result<ModifyOutcome, P::Error>
    where
        P: PreCommitPolicy,
        F: FnOnce(Option<ActivityEntry>) -> Option<ActivityEntry>,
    {
        let key = id.to_string();
        let mut state = self.writer.lock().await;
        let has_extra = !extra_ops.is_empty();

        let loaded_meta = match self.ensure_meta_lenient(&mut state).await {
            Ok(meta) => meta,
            Err(err) => {
                on_pre_commit_kv_error.on_pre_commit_error(
                    err,
                    id,
                    "reading activity checkpoint before writing",
                )?;
                if has_extra {
                    self.kv
                        .write_batch_kv(extra_ops)
                        .await
                        .map_err(P::batch_write_err)?;
                }
                return Ok(ModifyOutcome::Unchanged);
            }
        };

        let existing = match read_existing_entry(&self.kv, id, &key).await {
            Ok(ExistingRow::Corrupt(source)) => {
                state.mark_corrupt();
                if has_extra {
                    self.kv
                        .write_batch_kv(extra_ops)
                        .await
                        .map_err(P::batch_write_err)?;
                }
                return Ok(ModifyOutcome::PassedOverCorrupt { id, source });
            }
            Ok(ExistingRow::Missing) => None,
            Ok(ExistingRow::Present(entry)) => Some(entry),
            Err(err) => {
                on_pre_commit_kv_error.on_pre_commit_error(
                    err,
                    id,
                    "reading existing activity entry",
                )?;
                if has_extra {
                    self.kv
                        .write_batch_kv(extra_ops)
                        .await
                        .map_err(P::batch_write_err)?;
                }
                return Ok(ModifyOutcome::Unchanged);
            }
        };

        let existing_present = existing.is_some();
        let Some(entry) = f(existing.clone()) else {
            if has_extra {
                self.kv
                    .write_batch_kv(extra_ops)
                    .await
                    .map_err(P::batch_write_err)?;
            }
            return Ok(ModifyOutcome::Unchanged);
        };
        if existing.as_ref() == Some(&entry) {
            if has_extra {
                self.kv
                    .write_batch_kv(extra_ops)
                    .await
                    .map_err(P::batch_write_err)?;
            }
            return Ok(ModifyOutcome::Unchanged);
        }

        let validated: Result<(Priced, Option<ActivityMeta>), ActivityStoreError> = (|| {
            if entry.id() != id
                || (entry.finalized && matches!(entry.status(), ActivityStatus::Pending))
            {
                return Err(ActivityStoreError::InvalidEntry { id });
            }
            let delta = entry.net_delta().map_err(ActivityStoreError::Arithmetic)?;
            let next_meta =
                next_meta_clearing_pending_delete(loaded_meta.as_ref(), &id, existing_present)?;
            Ok((delta, next_meta))
        })();

        let (delta, next_meta) = match validated {
            Ok(valid) => valid,
            Err(err) => {
                if has_extra {
                    log::warn!(
                        "committing non-activity ops alone after activity defect on {id}: {err}"
                    );
                    self.kv
                        .write_batch_kv(extra_ops)
                        .await
                        .map_err(P::batch_write_err)?;
                    return Ok(ModifyOutcome::Unchanged);
                }
                on_pre_commit_kv_error.on_pre_commit_error(
                    err,
                    id,
                    "skipping activity write after defect for",
                )?;
                return Ok(ModifyOutcome::Unchanged);
            }
        };

        let mut ops = extra_ops;
        if let Some(meta) = &next_meta {
            ops.push(put_op(
                ACTIVITY_META_SECONDARY,
                ACTIVITY_CHECKPOINT_KEY,
                encode_activity_meta(meta),
            ));
        }
        ops.push(put_op(
            ACTIVITY_SECONDARY,
            key,
            encode_activity_entry(&entry),
        ));

        let write_res = if let Some(next_meta) = next_meta {
            let mut guard = MetaWriteGuard {
                committed: false,
                state: &mut state,
            };
            let res = self.kv.write_batch_kv(ops).await;
            if res.is_ok() {
                guard.state.meta = MetaCache::Loaded(next_meta);
                guard.committed = true;
            }
            res
        } else {
            let mut guard = RowWriteGuard {
                disarmed: false,
                state: &mut state,
            };
            let res = self.kv.write_batch_kv(ops).await;
            if res.is_ok() {
                guard.disarmed = true;
            }
            res
        };

        if let Err(kv_err) = write_res {
            if has_extra {
                return Err(P::batch_write_err(kv_err));
            }
            on_pre_commit_kv_error.on_empty_extra_write_error(kv_err, id)?;
            return Ok(ModifyOutcome::Unchanged);
        }

        if let Err(arith_err) = state.record_upsert(IndexedEntry { delta, entry }) {
            state.invalidate_index();
            on_pre_commit_kv_error.on_post_commit_arith_error(arith_err, id, has_extra)?;
            return Ok(ModifyOutcome::Written);
        }
        Ok(ModifyOutcome::Written)
    }

    /// Atomically updates `close_txs_<channel_id>`, optional checkpoint unpend, and
    /// `cc_<channel_id>` under the writer lock.
    ///
    /// Corrupt existing metadata or close rows are passed over without overwriting bytes and mark
    /// `corrupt_rows_present = true`.
    pub(crate) async fn update_channel_close<F>(
        &self,
        channel_id: ChannelId,
        update: F,
    ) -> Result<ModifyOutcome, ActivityStoreError>
    where
        F: FnOnce(
            Option<ActivityEntry>,
            ChannelCloseTxs,
            u64,
        ) -> Option<(ActivityEntry, ChannelCloseTxs)>,
    {
        let id = ActivityId::ChannelClose(channel_id);
        let entry_key = id.to_string();
        let meta_key = close_txs_key(channel_id);
        let mut state = self.writer.lock().await;
        let loaded_meta = self.ensure_meta_lenient(&mut state).await?;
        let checkpoint_count = loaded_meta.as_ref().map_or(0, |meta| meta.checkpoint_count);

        let existing_txs = match read_existing_close_txs(&self.kv, &meta_key).await? {
            ExistingCloseTxs::Corrupt(source) => {
                state.mark_corrupt();
                return Ok(ModifyOutcome::PassedOverCorrupt { id, source });
            }
            ExistingCloseTxs::Missing => ChannelCloseTxs::default(),
            ExistingCloseTxs::Present(txs) => txs,
        };
        let existing_entry = match read_existing_entry(&self.kv, id, &entry_key).await? {
            ExistingRow::Corrupt(source) => {
                state.mark_corrupt();
                return Ok(ModifyOutcome::PassedOverCorrupt { id, source });
            }
            ExistingRow::Missing => None,
            ExistingRow::Present(entry) => Some(entry),
        };
        let existing_present = existing_entry.is_some();

        let Some((entry, next_txs)) = update(
            existing_entry.clone(),
            existing_txs.clone(),
            checkpoint_count,
        ) else {
            return Ok(ModifyOutcome::Unchanged);
        };
        if existing_entry.as_ref() == Some(&entry) && next_txs == existing_txs {
            return Ok(ModifyOutcome::Unchanged);
        }
        if entry.id() != id
            || (entry.finalized && matches!(entry.status(), ActivityStatus::Pending))
        {
            return Err(ActivityStoreError::InvalidEntry { id });
        }
        let delta = entry.net_delta().map_err(ActivityStoreError::Arithmetic)?;
        let next_meta =
            next_meta_clearing_pending_delete(loaded_meta.as_ref(), &id, existing_present)?;

        let mut ops = Vec::with_capacity(3);
        if next_txs != existing_txs {
            ops.push(put_op(
                ACTIVITY_META_SECONDARY,
                meta_key,
                encode_channel_close_txs(&next_txs),
            ));
        }
        if let Some(meta) = &next_meta {
            ops.push(put_op(
                ACTIVITY_META_SECONDARY,
                ACTIVITY_CHECKPOINT_KEY,
                encode_activity_meta(meta),
            ));
        }
        ops.push(put_op(
            ACTIVITY_SECONDARY,
            entry_key,
            encode_activity_entry(&entry),
        ));

        let write_res = if let Some(next_meta) = next_meta {
            let mut guard = MetaWriteGuard {
                committed: false,
                state: &mut state,
            };
            let res = self.kv.write_batch_kv(ops).await;
            if res.is_ok() {
                guard.state.meta = MetaCache::Loaded(next_meta);
                guard.committed = true;
            }
            res
        } else {
            let mut guard = RowWriteGuard {
                disarmed: false,
                state: &mut state,
            };
            let res = self.kv.write_batch_kv(ops).await;
            if res.is_ok() {
                guard.disarmed = true;
            }
            res
        };
        write_res.map_err(ActivityStoreError::Kv)?;

        if let Err(arith_err) = state.record_upsert(IndexedEntry { delta, entry }) {
            state.invalidate_index();
            return Err(ActivityStoreError::Arithmetic(arith_err));
        }
        Ok(ModifyOutcome::Written)
    }

    pub(crate) async fn mark_corrupt(&self) {
        let mut state = self.writer.lock().await;
        state.mark_corrupt();
    }

    pub(crate) async fn live_entries(&self) -> Vec<ActivityEntry> {
        let state = self.writer.lock().await;
        match &state.scan {
            ScanState::Building { .. } => Vec::new(),
            ScanState::Ready(index) => index.live.values().cloned().collect(),
        }
    }

    pub(crate) async fn close_txids_for(
        &self,
        channel_ids: &[ChannelId],
    ) -> Result<Vec<Txid>, ActivityStoreError> {
        let mut txids = Vec::new();
        for &channel_id in channel_ids {
            let key = close_txs_key(channel_id);
            match read_existing_close_txs(&self.kv, &key).await? {
                ExistingCloseTxs::Corrupt(_) => {
                    self.mark_corrupt().await;
                }
                ExistingCloseTxs::Missing => {}
                ExistingCloseTxs::Present(close_txs) => {
                    if let Some(close_txid) = close_txs.close_txid {
                        txids.push(close_txid);
                    }
                    txids.extend(close_txs.txs.keys().copied());
                }
            }
        }
        Ok(txids)
    }

    /// Reconciles a settled balance snapshot against `opening_balance + checkpoint_balance + sum`
    /// under the writer lock so concurrent pruning cannot race `settled_sum`.
    #[expect(
        clippy::too_many_lines,
        reason = "single writer-lock reconciliation state machine"
    )]
    pub(crate) async fn reconcile_settled_snapshot(
        &self,
        snapshot: SettledReconcileSnapshot,
        pending_candidate: &mut Option<PendingCandidate>,
    ) -> Result<SettledReconcileResult, ActivityStoreError> {
        let mut state = self.writer.lock().await;
        let meta = match self.ensure_meta_strict(&mut state).await {
            Ok(meta) => meta,
            Err(ActivityStoreError::CorruptMeta(_)) => {
                *pending_candidate = None;
                return Ok(SettledReconcileResult::Suspended(
                    ReconcileSuspendReason::CorruptRows,
                ));
            }
            Err(err) => return Err(err),
        };
        if !meta.pending_delete.is_empty() {
            return Ok(SettledReconcileResult::PendingDelete);
        }

        let (corrupt_rows_present, unpriced_present, entries_sum, unattr_count, newest_unattr) =
            match &state.scan {
                ScanState::Building { .. } => return Ok(SettledReconcileResult::ScanPending),
                ScanState::Ready(index) => {
                    let corrupt =
                        index.corrupt_rows_present || matches!(state.meta, MetaCache::Corrupt);
                    let unpriced = !index.unpriced.is_empty();
                    let sum = if corrupt || unpriced {
                        None
                    } else {
                        index
                            .total_entries_sum()
                            .map_err(ActivityStoreError::Arithmetic)?
                    };
                    (
                        corrupt,
                        unpriced,
                        sum,
                        index.unattributed.len(),
                        index.unattributed.last().copied(),
                    )
                }
            };

        let gate = SettledSnapshotGate {
            index_ready: true,
            lightning_synced_after_start: snapshot
                .lightning_synced_secs
                .is_some_and(|t| t > snapshot.wallet_started_at_secs),
            onchain_synced_after_start: snapshot
                .onchain_synced_secs
                .is_some_and(|t| t > snapshot.wallet_started_at_secs),
            balance_uncounted: snapshot.balance_uncounted,
            has_blocking_pending_part: snapshot.has_blocking_pending_part,
            has_pending_outbound_htlcs: snapshot.has_pending_outbound_htlcs,
            has_negotiating_onchain_send: snapshot.has_negotiating_onchain_send,
            unpriced_present,
            corrupt_rows_present,
        };
        if gate.corrupt_rows_present {
            *pending_candidate = None;
            return Ok(SettledReconcileResult::Suspended(
                ReconcileSuspendReason::CorruptRows,
            ));
        }
        if gate.unpriced_present {
            *pending_candidate = None;
            return Ok(SettledReconcileResult::Suspended(
                ReconcileSuspendReason::UnpricedEntries,
            ));
        }
        if !gate.is_settled() {
            return Ok(SettledReconcileResult::GateNotSettled);
        }
        let Some(entries_sum) = entries_sum else {
            *pending_candidate = None;
            return Ok(SettledReconcileResult::Suspended(
                ReconcileSuspendReason::UnpricedEntries,
            ));
        };
        let (Some(lightning_secs), Some(onchain_secs)) =
            (snapshot.lightning_synced_secs, snapshot.onchain_synced_secs)
        else {
            return Ok(SettledReconcileResult::GateNotSettled);
        };

        let max_pending_un = meta
            .pending_delete
            .keys()
            .filter_map(|id| match id {
                ActivityId::Unattributed(ep) => Some(*ep),
                _ => None,
            })
            .max();
        let max_seen_un = [
            newest_unattr,
            max_pending_un,
            state.last_emitted_unattributed,
        ]
        .into_iter()
        .flatten()
        .max();
        let next_unattr = match max_seen_un {
            None => UnattributedId(1),
            Some(prev) => UnattributedId(prev.0.checked_add(1).ok_or(
                ActivityStoreError::Arithmetic(ActivityArithmeticError::CountOverflow {
                    added: 1,
                    count: prev.0,
                }),
            )?),
        };
        let budget = UnattributedBudget::from_state(unattr_count, newest_unattr, next_unattr);
        let outcome = reconcile_settled(&ReconcileInput {
            meta: &meta,
            settled_balance: snapshot.settled_balance,
            entries_sum,
            corrupt_rows_present: false,
            unpriced_present: false,
            unattributed: budget,
            now_secs: snapshot.now_secs,
        })
        .map_err(ActivityStoreError::Arithmetic)?;

        match outcome {
            ReconcileOutcome::Balanced => {
                *pending_candidate = None;
                Ok(SettledReconcileResult::Balanced)
            }
            ReconcileOutcome::Suspended { reason } => {
                *pending_candidate = None;
                Ok(SettledReconcileResult::Suspended(reason))
            }
            ReconcileOutcome::SetOpeningBalance { opening_balance } => match confirm_across_syncs(
                *pending_candidate,
                opening_balance,
                lightning_secs,
                onchain_secs,
            ) {
                ConfirmStatus::Confirmed(confirmed_balance) => {
                    let next_meta = ActivityMeta {
                        opening_balance: Some(confirmed_balance),
                        updated_at_secs: snapshot.now_secs,
                        ..meta
                    };
                    persist_meta(&self.kv, &mut state, next_meta).await?;
                    *pending_candidate = None;
                    Ok(SettledReconcileResult::OpeningBalanceSet(confirmed_balance))
                }
                ConfirmStatus::Pending(cand) => {
                    *pending_candidate = Some(cand);
                    Ok(SettledReconcileResult::AwaitingConfirmation(cand))
                }
            },
            ReconcileOutcome::EmitUnattributed(entry) => {
                let ActivityKind::Unattributed { delta, episode } = entry.kind else {
                    unreachable!("EmitUnattributed always wraps ActivityKind::Unattributed");
                };
                match confirm_across_syncs(*pending_candidate, delta, lightning_secs, onchain_secs)
                {
                    ConfirmStatus::Pending(cand) => {
                        *pending_candidate = Some(cand);
                        Ok(SettledReconcileResult::AwaitingConfirmation(cand))
                    }
                    ConfirmStatus::Confirmed(_) => {
                        *pending_candidate = None;
                        let id = entry.id();
                        let key = id.to_string();
                        let mut row_guard = RowWriteGuard {
                            disarmed: false,
                            state: &mut state,
                        };
                        if let Err(source) =
                            row_guard_write(&self.kv, &key, encode_activity_entry(&entry)).await
                        {
                            return Err(ActivityStoreError::Kv(kv_io(
                                KvOperation::Write {
                                    primary: PRIMARY.to_string(),
                                    secondary: ACTIVITY_SECONDARY.to_string(),
                                    key,
                                },
                                source,
                            )));
                        }
                        row_guard.disarmed = true;
                        drop(row_guard);
                        state.last_emitted_unattributed = Some(episode);
                        if let Err(arith_err) = state.record_upsert(IndexedEntry {
                            delta: Priced::Known(delta),
                            entry,
                        }) {
                            state.invalidate_index();
                            return Err(ActivityStoreError::Arithmetic(arith_err));
                        }
                        Ok(SettledReconcileResult::EmittedUnattributed { delta, id: episode })
                    }
                }
            }
            ReconcileOutcome::CoalesceUnattributed {
                id: episode,
                delta_adjustment,
            } => match confirm_across_syncs(
                *pending_candidate,
                delta_adjustment,
                lightning_secs,
                onchain_secs,
            ) {
                ConfirmStatus::Pending(cand) => {
                    *pending_candidate = Some(cand);
                    Ok(SettledReconcileResult::AwaitingConfirmation(cand))
                }
                ConfirmStatus::Confirmed(_) => {
                    *pending_candidate = None;
                    let id = ActivityId::Unattributed(episode);
                    let key = id.to_string();
                    let existing = match read_existing_entry(&self.kv, id, &key).await? {
                        ExistingRow::Corrupt(_) => {
                            state.mark_corrupt();
                            return Ok(SettledReconcileResult::Suspended(
                                ReconcileSuspendReason::CorruptRows,
                            ));
                        }
                        ExistingRow::Missing => {
                            state.invalidate_index();
                            return Ok(SettledReconcileResult::ScanPending);
                        }
                        ExistingRow::Present(entry) => entry,
                    };
                    let ActivityKind::Unattributed {
                        delta: old_delta, ..
                    } = existing.kind
                    else {
                        state.mark_corrupt();
                        return Ok(SettledReconcileResult::Suspended(
                            ReconcileSuspendReason::CorruptRows,
                        ));
                    };
                    let new_delta = old_delta.checked_add(delta_adjustment).ok_or(
                        ActivityStoreError::Arithmetic(ActivityArithmeticError::SignedOverflow {
                            lhs: old_delta,
                            operation: ArithmeticOp::SettledDeltaAdjustment,
                            rhs: delta_adjustment,
                        }),
                    )?;
                    let updated = ActivityEntry {
                        created_at_secs: existing.created_at_secs,
                        finalized: true,
                        kind: ActivityKind::Unattributed {
                            delta: new_delta,
                            episode,
                        },
                    };
                    let mut row_guard = RowWriteGuard {
                        disarmed: false,
                        state: &mut state,
                    };
                    if let Err(source) =
                        row_guard_write(&self.kv, &key, encode_activity_entry(&updated)).await
                    {
                        return Err(ActivityStoreError::Kv(kv_io(
                            KvOperation::Write {
                                primary: PRIMARY.to_string(),
                                secondary: ACTIVITY_SECONDARY.to_string(),
                                key,
                            },
                            source,
                        )));
                    }
                    row_guard.disarmed = true;
                    drop(row_guard);
                    if let Err(arith_err) = state.record_upsert(IndexedEntry {
                        delta: Priced::Known(new_delta),
                        entry: updated,
                    }) {
                        state.invalidate_index();
                        return Err(ActivityStoreError::Arithmetic(arith_err));
                    }
                    Ok(SettledReconcileResult::CoalescedUnattributed {
                        delta_adjustment,
                        id: episode,
                    })
                }
            },
        }
    }

    /// Serves one page directly from `PaginatedKVStore::list_paginated` without waiting for the
    /// background `ActivityIndex` scan.
    pub(crate) async fn read_page(
        &self,
        cursor: Option<ActivityCursor>,
        runtime: &Handle,
    ) -> Result<ActivityPage<ActivityPageEntry>, ActivityPageError> {
        let page_token = match cursor.as_ref() {
            None => None,
            Some(cursor) => {
                let text = String::from_utf8(cursor.as_bytes().to_vec()).map_err(|source| {
                    ActivityPageError::InvalidCursor {
                        cursor: cursor.clone(),
                        source: InvalidCursorCause::NotUtf8(source),
                    }
                })?;
                Some(PageToken::new(text))
            }
        };
        let response = match self
            .kv
            .list_page(PRIMARY, ACTIVITY_SECONDARY, page_token)
            .await
        {
            Ok(response) => response,
            Err(source) => {
                if source.kind() == io::ErrorKind::InvalidInput
                    && let Some(cursor) = cursor
                {
                    return Err(ActivityPageError::InvalidCursor {
                        cursor,
                        source: InvalidCursorCause::Rejected(source.into()),
                    });
                }
                return Err(ActivityPageError::List {
                    source: kv_io(
                        KvOperation::List {
                            primary: PRIMARY.to_string(),
                            secondary: ACTIVITY_SECONDARY.to_string(),
                        },
                        source,
                    ),
                });
            }
        };
        let next = response.next_page_token.and_then(|token| {
            match ActivityCursor::new(token.as_str().as_bytes().to_vec()) {
                Ok(cursor) => Some(cursor),
                Err(error) => {
                    log::warn!(
                        "dropping empty page token from store listing {PRIMARY}/{ACTIVITY_SECONDARY}: {error}"
                    );
                    None
                }
            }
        });
        let meta = match read_meta_raw(&self.kv).await {
            Ok(meta) => meta,
            Err(MetaReadError::Corrupt(source)) => {
                return Err(ActivityPageError::CorruptMeta {
                    next,
                    source: Box::new(source),
                });
            }
            Err(MetaReadError::Kv(source)) => return Err(ActivityPageError::Kv { next, source }),
        };

        let entries =
            read_page_entries(&self.kv, &response.keys, &meta, next.as_ref(), runtime).await?;
        let checkpoint = if next.is_none() { meta.summary() } else { None };
        Ok(ActivityPage {
            entries,
            checkpoint,
            next,
        })
    }

    /// Completes any durable `pending_delete` batch left by an interrupted checkpoint without
    /// re-adding `checkpoint_balance`.
    pub(crate) async fn resume_pending_delete(
        &self,
        now_secs: u64,
    ) -> Result<ResumeOutcome, ActivityStoreError> {
        let mut state = self.writer.lock().await;
        let meta = self.ensure_meta_strict(&mut state).await?;
        if meta.pending_delete.is_empty() {
            return Ok(ResumeOutcome::Idle);
        }
        let deleted = self
            .finish_pending_delete(&mut state, &meta, now_secs)
            .await?;
        Ok(ResumeOutcome::Deleted { count: deleted })
    }

    /// Runs one bounded checkpoint batch under the writer lock.
    ///
    /// Callers must invoke this only after acknowledging the triggering node event.
    pub(crate) async fn run_checkpoint_step(
        &self,
        max_entries: MaxActivityEntries,
        now_secs: u64,
    ) -> Result<CheckpointStepOutcome, ActivityStoreError> {
        let mut state = self.writer.lock().await;
        let meta = self.ensure_meta_strict(&mut state).await?;
        if !meta.pending_delete.is_empty() {
            let deleted = self
                .finish_pending_delete(&mut state, &meta, now_secs)
                .await?;
            return Ok(CheckpointStepOutcome::ResumedDelete { deleted });
        }
        let entries = match &state.scan {
            ScanState::Building { .. } => {
                return Ok(CheckpointStepOutcome::SuspendedScanPending);
            }
            ScanState::Ready(index) => {
                if index.entries.len() <= max_entries.get() {
                    return Ok(CheckpointStepOutcome::NoOp);
                }
                index.entries_oldest_first()
            }
        };

        let plan = plan_checkpoint(&meta, max_entries, &entries, now_secs)
            .map_err(ActivityStoreError::Arithmetic)?;
        match plan {
            CheckpointPlan::NoOp => Ok(CheckpointStepOutcome::NoOp),
            CheckpointPlan::ResumeDelete { .. } => {
                let deleted = self
                    .finish_pending_delete(&mut state, &meta, now_secs)
                    .await?;
                Ok(CheckpointStepOutcome::ResumedDelete { deleted })
            }
            CheckpointPlan::Prune {
                folded_ids,
                folded_delta,
                phase2_meta,
            } => {
                if let ScanState::Ready(index) = &state.scan {
                    let _ = apply_checkpoint_phase1_to_settled_sum(index.settled_sum, folded_delta)
                        .map_err(ActivityStoreError::Arithmetic)?;
                }
                let mut ops = Vec::with_capacity(folded_ids.len().saturating_mul(2) + 1);
                for &id in &folded_ids {
                    push_prune_delete_ops(&mut ops, id);
                }
                ops.push(put_op(
                    ACTIVITY_META_SECONDARY,
                    ACTIVITY_CHECKPOINT_KEY,
                    encode_activity_meta(&phase2_meta),
                ));
                let mut guard = MetaWriteGuard {
                    committed: false,
                    state: &mut state,
                };
                self.kv
                    .write_batch_kv(ops)
                    .await
                    .map_err(ActivityStoreError::Kv)?;
                guard.state.meta = MetaCache::Loaded(phase2_meta);
                if let ScanState::Ready(index) = &mut guard.state.scan
                    && let Err(arith_err) = index.apply_phase1_prune(&folded_ids, folded_delta)
                {
                    guard.state.invalidate_index();
                    guard.committed = true;
                    return Err(ActivityStoreError::Arithmetic(arith_err));
                }
                guard.committed = true;
                Ok(CheckpointStepOutcome::Pruned {
                    folded_count: folded_ids.len(),
                    folded_delta,
                })
            }
        }
    }

    /// Scans `tender/activity` in pages without holding the writer lock, then merges concurrent
    /// live upserts by key and marks the index ready.
    ///
    /// On a transient KV I/O error the index remains unready with buffered updates preserved so a
    /// subsequent retry can complete the scan.
    pub(crate) async fn run_index_scan(&self) -> Result<(), ActivityStoreError> {
        if self
            .scan_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Ok(());
        }
        let _guard = ScanGuard(Arc::clone(&self.scan_in_flight));

        loop {
            let start_gen = {
                let state = self.writer.lock().await;
                if matches!(state.scan, ScanState::Ready(_)) {
                    return Ok(());
                }
                state.scan_generation
            };

            let (scanned_newest_first, scan_corrupt) = scan_all_pages(&self.kv).await?;
            let mut state = self.writer.lock().await;
            if state.scan_generation != start_gen {
                continue;
            }
            let _ = self.ensure_meta_lenient(&mut state).await?;
            if state.scan_generation != start_gen {
                continue;
            }
            return commit_scanned_index(&mut state, scanned_newest_first, scan_corrupt);
        }
    }

    #[cfg(test)]
    pub(crate) fn spawn_index_scan(
        &self,
        handle: &Handle,
    ) -> JoinHandle<Result<(), ActivityStoreError>> {
        let store = self.clone();
        handle.spawn(async move { store.run_index_scan().await })
    }

    pub(crate) async fn index_snapshot(&self) -> IndexSnapshot {
        let state = self.writer.lock().await;
        let corrupt_meta = matches!(state.meta, MetaCache::Corrupt);
        let meta = match &state.meta {
            MetaCache::Loaded(meta) => Some(meta.clone()),
            MetaCache::Corrupt | MetaCache::Unloaded => None,
        };
        match &state.scan {
            ScanState::Building {
                corrupt_rows_present,
                ..
            } => IndexSnapshot {
                corrupt_meta,
                corrupt_rows_present: *corrupt_rows_present || corrupt_meta,
                entry_count: 0,
                index_ready: false,
                live_count: 0,
                meta,
                newest_unattributed: None,
                order: Vec::new(),
                settled_sum: SignedMsat::ZERO,
                total_entries_sum: EntriesSum::PendingScan,
                unattributed_count: 0,
                unpriced_present: false,
            },
            ScanState::Ready(index) => IndexSnapshot {
                corrupt_meta,
                corrupt_rows_present: index.corrupt_rows_present || corrupt_meta,
                entry_count: index.entries.len(),
                index_ready: true,
                live_count: index.live.len(),
                meta,
                newest_unattributed: index.unattributed.last().copied(),
                order: index.order.iter().copied().collect(),
                settled_sum: index.settled_sum,
                total_entries_sum: match index.total_entries_sum() {
                    Ok(Some(sum)) => EntriesSum::Known(sum),
                    Ok(None) => EntriesSum::Unpriced,
                    Err(err) => EntriesSum::Overflow(err),
                },
                unattributed_count: index.unattributed.len(),
                unpriced_present: !index.unpriced.is_empty(),
            },
        }
    }

    async fn ensure_meta_strict(
        &self,
        state: &mut WriterState,
    ) -> Result<ActivityMeta, ActivityStoreError> {
        if let MetaCache::Loaded(meta) = &state.meta {
            return Ok(meta.clone());
        }
        let was_corrupt = matches!(state.meta, MetaCache::Corrupt);
        match read_meta_raw(&self.kv).await {
            Ok(meta) => {
                state.meta = MetaCache::Loaded(meta.clone());
                if was_corrupt {
                    state.invalidate_index();
                }
                Ok(meta)
            }
            Err(MetaReadError::Corrupt(source)) => {
                state.meta = MetaCache::Corrupt;
                state.mark_corrupt();
                Err(ActivityStoreError::CorruptMeta(Box::new(source)))
            }
            Err(MetaReadError::Kv(source)) => Err(ActivityStoreError::Kv(source)),
        }
    }

    async fn ensure_meta_lenient(
        &self,
        state: &mut WriterState,
    ) -> Result<Option<ActivityMeta>, ActivityStoreError> {
        match &state.meta {
            MetaCache::Loaded(meta) => return Ok(Some(meta.clone())),
            MetaCache::Corrupt => {
                state.mark_corrupt();
                return Ok(None);
            }
            MetaCache::Unloaded => {}
        }
        match read_meta_raw(&self.kv).await {
            Ok(meta) => {
                state.meta = MetaCache::Loaded(meta.clone());
                Ok(Some(meta))
            }
            Err(MetaReadError::Corrupt(source)) => {
                log::warn!(
                    "passing over corrupt activity checkpoint {PRIMARY}/{ACTIVITY_META_SECONDARY}/{ACTIVITY_CHECKPOINT_KEY}: {source}"
                );
                state.meta = MetaCache::Corrupt;
                state.mark_corrupt();
                Ok(None)
            }
            Err(MetaReadError::Kv(source)) => Err(ActivityStoreError::Kv(source)),
        }
    }

    async fn finish_pending_delete(
        &self,
        state: &mut WriterState,
        meta: &ActivityMeta,
        now_secs: u64,
    ) -> Result<usize, ActivityStoreError> {
        let CheckpointPlan::ResumeDelete {
            pending_delete,
            cleared_meta,
        } = plan_checkpoint(meta, MaxActivityEntries::default(), &[], now_secs)
            .map_err(ActivityStoreError::Arithmetic)?
        else {
            return Ok(0);
        };
        let total_deleted = pending_delete.len();
        let mut chunks: Vec<(Vec<ActivityId>, Vec<BatchOp>)> = Vec::new();
        let mut current_ids = Vec::new();
        let mut current_ops = Vec::new();
        for &id in pending_delete.keys() {
            let cost = if matches!(id, ActivityId::ChannelClose(_)) {
                2
            } else {
                1
            };
            if current_ops.len() + cost > MAX_BATCH_OPS {
                chunks.push((
                    std::mem::take(&mut current_ids),
                    std::mem::take(&mut current_ops),
                ));
            }
            current_ids.push(id);
            push_prune_delete_ops(&mut current_ops, id);
        }
        if !current_ops.is_empty() {
            chunks.push((current_ids, current_ops));
        }
        let meta_op = put_op(
            ACTIVITY_META_SECONDARY,
            ACTIVITY_CHECKPOINT_KEY,
            encode_activity_meta(&cleared_meta),
        );
        match chunks.last_mut() {
            Some((_, last_ops)) if last_ops.len() < MAX_BATCH_OPS => {
                last_ops.push(meta_op);
            }
            _ => {
                chunks.push((Vec::new(), vec![meta_op]));
            }
        }
        let mut guard = MetaWriteGuard {
            committed: false,
            state,
        };
        for (chunk_ids, ops) in chunks {
            self.kv
                .write_batch_kv(ops)
                .await
                .map_err(ActivityStoreError::Kv)?;
            for id in chunk_ids {
                guard.state.record_delete_if_building(id);
            }
        }
        guard.state.meta = MetaCache::Loaded(cleared_meta);
        guard.committed = true;
        Ok(total_deleted)
    }
}

fn push_prune_delete_ops(ops: &mut Vec<BatchOp>, id: ActivityId) {
    ops.push(remove_op(ACTIVITY_SECONDARY, id.to_string()));
    if let ActivityId::ChannelClose(channel_id) = id {
        ops.push(remove_op(
            ACTIVITY_META_SECONDARY,
            close_txs_key(channel_id),
        ));
    }
}

fn next_meta_clearing_pending_delete(
    loaded_meta: Option<&ActivityMeta>,
    id: &ActivityId,
    existing_present: bool,
) -> Result<Option<ActivityMeta>, ActivityStoreError> {
    let Some(meta) = loaded_meta else {
        return Ok(None);
    };
    if !meta.pending_delete.contains_key(id) {
        return Ok(None);
    }
    let mut next_meta = meta.clone();
    if existing_present {
        unpend_key(&mut next_meta, id).map_err(ActivityStoreError::Arithmetic)?;
    } else {
        // Phase 2 already removed the row from disk, so keep its folded delta and count.
        next_meta.pending_delete.remove(id);
    }
    Ok(Some(next_meta))
}

async fn persist_meta(
    kv: &KvStore,
    state: &mut WriterState,
    next_meta: ActivityMeta,
) -> Result<(), ActivityStoreError> {
    let mut guard = MetaWriteGuard {
        committed: false,
        state,
    };
    write_meta_raw(kv, &next_meta).await?;
    guard.state.meta = MetaCache::Loaded(next_meta);
    guard.committed = true;
    Ok(())
}

async fn row_guard_write(kv: &KvStore, key: &str, bytes: Vec<u8>) -> Result<(), io::Error> {
    kv.write(PRIMARY, ACTIVITY_SECONDARY, key, bytes).await
}

enum MetaReadError {
    Corrupt(CorruptMetaError),
    Kv(KvError),
}

enum ExistingCloseTxs {
    Corrupt(CorruptRowError),
    Missing,
    Present(ChannelCloseTxs),
}

async fn read_existing_close_txs(
    kv: &KvStore,
    key: &str,
) -> Result<ExistingCloseTxs, ActivityStoreError> {
    match kv
        .read_optional(PRIMARY, ACTIVITY_META_SECONDARY, key)
        .await
    {
        Err(source) if source.kind() == io::ErrorKind::InvalidData => {
            let kv_err = kv_io(
                KvOperation::Read {
                    primary: PRIMARY.to_string(),
                    secondary: ACTIVITY_META_SECONDARY.to_string(),
                    key: key.to_string(),
                },
                source,
            );
            log::warn!(
                "passing over unreadable channel close metadata {PRIMARY}/{ACTIVITY_META_SECONDARY}/{key}: {kv_err}"
            );
            Ok(ExistingCloseTxs::Corrupt(CorruptRowError::UnreadableValue(
                kv_err,
            )))
        }
        Err(source) => Err(ActivityStoreError::Kv(kv_io(
            KvOperation::Read {
                primary: PRIMARY.to_string(),
                secondary: ACTIVITY_META_SECONDARY.to_string(),
                key: key.to_string(),
            },
            source,
        ))),
        Ok(None) => Ok(ExistingCloseTxs::Missing),
        Ok(Some(bytes)) => match decode_channel_close_txs(&bytes) {
            Err(decode_err) => {
                log::warn!(
                    "passing over corrupt channel close metadata {PRIMARY}/{ACTIVITY_META_SECONDARY}/{key}: {decode_err}"
                );
                Ok(ExistingCloseTxs::Corrupt(CorruptRowError::Decode(
                    decode_err,
                )))
            }
            Ok(txs) => Ok(ExistingCloseTxs::Present(txs)),
        },
    }
}

enum ExistingRow {
    Corrupt(CorruptRowError),
    Missing,
    Present(ActivityEntry),
}

async fn read_existing_entry(
    kv: &KvStore,
    id: ActivityId,
    key: &str,
) -> Result<ExistingRow, ActivityStoreError> {
    match kv.read_optional(PRIMARY, ACTIVITY_SECONDARY, key).await {
        Err(source) if source.kind() == io::ErrorKind::InvalidData => {
            let kv_err = kv_io(
                KvOperation::Read {
                    primary: PRIMARY.to_string(),
                    secondary: ACTIVITY_SECONDARY.to_string(),
                    key: key.to_string(),
                },
                source,
            );
            log::warn!(
                "passing over unreadable activity record {PRIMARY}/{ACTIVITY_SECONDARY}/{key}: {kv_err}"
            );
            Ok(ExistingRow::Corrupt(CorruptRowError::UnreadableValue(
                kv_err,
            )))
        }
        Err(source) => Err(ActivityStoreError::Kv(kv_io(
            KvOperation::Read {
                primary: PRIMARY.to_string(),
                secondary: ACTIVITY_SECONDARY.to_string(),
                key: key.to_string(),
            },
            source,
        ))),
        Ok(None) => Ok(ExistingRow::Missing),
        Ok(Some(bytes)) => match decode_activity_entry(id, &bytes) {
            Err(decode_err) => {
                log::warn!(
                    "passing over corrupt activity record {PRIMARY}/{ACTIVITY_SECONDARY}/{key}: {decode_err}"
                );
                Ok(ExistingRow::Corrupt(CorruptRowError::Decode(decode_err)))
            }
            Ok(entry) => Ok(ExistingRow::Present(entry)),
        },
    }
}

/// The entries of `keys` in their order, and the error of the first key that has one.
async fn read_page_entries(
    kv: &KvStore,
    keys: &[String],
    meta: &ActivityMeta,
    next: Option<&ActivityCursor>,
    runtime: &Handle,
) -> Result<Vec<ActivityPageEntry>, ActivityPageError> {
    let pending_delete = Arc::new(meta.pending_delete.clone());
    let mut entries = Vec::with_capacity(keys.len());
    // Fixed chunks: VSS answers a connection's requests in turn, so a sliding window would hold a
    // monitor write behind the whole page.
    for chunk in keys.chunks(PAGE_READ_CONCURRENCY) {
        let mut set = JoinSet::new();
        for (offset, key) in chunk.iter().cloned().enumerate() {
            let kv = kv.clone();
            let pending_delete = Arc::clone(&pending_delete);
            let next = next.cloned();
            set.spawn_on(
                async move {
                    let read = read_page_entry(&kv, key, &pending_delete, next.as_ref()).await;
                    (offset, read)
                },
                runtime,
            );
        }
        let mut reads = Vec::with_capacity(chunk.len());
        while let Some(joined) = set.join_next().await {
            reads.push(joined.map_err(|source| ActivityPageError::Task {
                next: next.cloned(),
                source,
            })?);
        }
        reads.sort_unstable_by_key(|(offset, _)| *offset);
        for (_, read) in reads {
            entries.extend(read?);
        }
    }
    Ok(entries)
}

async fn read_page_entry(
    kv: &KvStore,
    key: String,
    pending_delete: &BTreeMap<ActivityId, SignedMsat>,
    next: Option<&ActivityCursor>,
) -> Result<Option<ActivityPageEntry>, ActivityPageError> {
    let id = match key.parse::<ActivityId>() {
        Ok(id) => id,
        Err(source) => {
            let error = ActivityEntryError::InvalidKey {
                key: key.clone(),
                source,
            };
            log::warn!("activity list entry problem: {error}");
            return Ok(Some(ActivityPageEntry::Problem {
                error,
                id: None,
                key,
            }));
        }
    };
    if pending_delete.contains_key(&id) {
        return Ok(None);
    }
    match kv.read_optional(PRIMARY, ACTIVITY_SECONDARY, &key).await {
        Ok(None) => Ok(None),
        Ok(Some(bytes)) => match decode_activity_entry(id, &bytes) {
            Ok(entry) => Ok(Some(ActivityPageEntry::Entry(entry))),
            Err(source) => {
                let error = ActivityEntryError::CorruptRecord {
                    id,
                    key: key.clone(),
                    source,
                };
                log::warn!("activity list entry problem: {error}");
                Ok(Some(ActivityPageEntry::Problem {
                    error,
                    id: Some(id),
                    key,
                }))
            }
        },
        Err(source) if source.kind() == io::ErrorKind::InvalidData => {
            let kv_err = kv_io(
                KvOperation::Read {
                    primary: PRIMARY.to_string(),
                    secondary: ACTIVITY_SECONDARY.to_string(),
                    key: key.clone(),
                },
                source,
            );
            let error = ActivityEntryError::UnreadableValue { id, source: kv_err };
            log::warn!("activity list entry problem: {error}");
            Ok(Some(ActivityPageEntry::Problem {
                error,
                id: Some(id),
                key,
            }))
        }
        Err(source) => Err(ActivityPageError::Kv {
            next: next.cloned(),
            source: kv_io(
                KvOperation::Read {
                    primary: PRIMARY.to_string(),
                    secondary: ACTIVITY_SECONDARY.to_string(),
                    key,
                },
                source,
            ),
        }),
    }
}

async fn scan_all_pages(kv: &KvStore) -> Result<(Vec<IndexedEntry>, bool), ActivityStoreError> {
    let mut scanned_newest_first = Vec::new();
    let mut scan_corrupt = false;
    let mut page_token = None;
    loop {
        let response = kv
            .list_page(PRIMARY, ACTIVITY_SECONDARY, page_token)
            .await
            .map_err(|source| {
                ActivityStoreError::Kv(kv_io(
                    KvOperation::List {
                        primary: PRIMARY.to_string(),
                        secondary: ACTIVITY_SECONDARY.to_string(),
                    },
                    source,
                ))
            })?;

        for chunk in response.keys.chunks(SCAN_READ_CONCURRENCY) {
            let mut set = JoinSet::new();
            for (offset, key) in chunk.iter().cloned().enumerate() {
                let kv = kv.clone();
                set.spawn(async move {
                    let outcome = scan_one_key(&kv, &key).await;
                    (offset, outcome)
                });
            }
            let mut results: Vec<Option<ScannedKey>> = (0..chunk.len()).map(|_| None).collect();
            while let Some(joined) = set.join_next().await {
                let (offset, outcome) = joined.map_err(ActivityStoreError::ScanTask)?;
                let scanned = outcome?;
                if let Some(slot) = results.get_mut(offset) {
                    *slot = Some(scanned);
                }
            }
            for item in results.into_iter().flatten() {
                match item {
                    ScannedKey::Corrupt => scan_corrupt = true,
                    ScannedKey::Entry(indexed) => scanned_newest_first.push(indexed),
                    ScannedKey::Missing => {}
                }
            }
        }

        match response.next_page_token {
            Some(token) => page_token = Some(token),
            None => return Ok((scanned_newest_first, scan_corrupt)),
        }
    }
}

fn commit_scanned_index(
    state: &mut WriterState,
    scanned_newest_first: Vec<IndexedEntry>,
    scan_corrupt: bool,
) -> Result<(), ActivityStoreError> {
    let ScanState::Building {
        corrupt_rows_present: building_corrupt,
        pending_updates,
        ..
    } = &mut state.scan
    else {
        return Ok(());
    };
    let mut pending_updates = std::mem::take(pending_updates);
    let corrupt = scan_corrupt || *building_corrupt;
    let pending_delete = match &state.meta {
        MetaCache::Loaded(meta) => Some(&meta.pending_delete),
        MetaCache::Corrupt | MetaCache::Unloaded => None,
    };

    let mut index = ActivityIndex {
        corrupt_rows_present: corrupt,
        ..ActivityIndex::default()
    };
    for scanned in scanned_newest_first.into_iter().rev() {
        let id = scanned.entry.id();
        if pending_delete.is_some_and(|pending| pending.contains_key(&id)) {
            pending_updates.remove(&id);
            continue;
        }
        match pending_updates.remove(&id) {
            Some(PendingIndexUpdate::Deleted) => {}
            Some(PendingIndexUpdate::Upsert { entry, .. }) => {
                index
                    .apply_upsert(entry)
                    .map_err(ActivityStoreError::Arithmetic)?;
            }
            None => {
                index
                    .apply_upsert(scanned)
                    .map_err(ActivityStoreError::Arithmetic)?;
            }
        }
    }

    let mut remaining: Vec<(u64, IndexedEntry)> = pending_updates
        .into_iter()
        .filter_map(|(id, update)| {
            if pending_delete.is_some_and(|pending| pending.contains_key(&id)) {
                return None;
            }
            match update {
                PendingIndexUpdate::Deleted => None,
                PendingIndexUpdate::Upsert { entry, seq } => Some((seq, entry)),
            }
        })
        .collect();
    remaining.sort_by_key(|(seq, _)| *seq);
    for (_, entry) in remaining {
        index
            .apply_upsert(entry)
            .map_err(ActivityStoreError::Arithmetic)?;
    }

    state.scan = ScanState::Ready(index);
    Ok(())
}

async fn read_meta_raw(kv: &KvStore) -> Result<ActivityMeta, MetaReadError> {
    let bytes = match kv
        .read_optional(PRIMARY, ACTIVITY_META_SECONDARY, ACTIVITY_CHECKPOINT_KEY)
        .await
    {
        Ok(bytes) => bytes,
        Err(source) if source.kind() == io::ErrorKind::InvalidData => {
            return Err(MetaReadError::Corrupt(CorruptMetaError::UnreadableValue(
                kv_io(
                    KvOperation::Read {
                        primary: PRIMARY.to_string(),
                        secondary: ACTIVITY_META_SECONDARY.to_string(),
                        key: ACTIVITY_CHECKPOINT_KEY.to_string(),
                    },
                    source,
                ),
            )));
        }
        Err(source) => {
            return Err(MetaReadError::Kv(kv_io(
                KvOperation::Read {
                    primary: PRIMARY.to_string(),
                    secondary: ACTIVITY_META_SECONDARY.to_string(),
                    key: ACTIVITY_CHECKPOINT_KEY.to_string(),
                },
                source,
            )));
        }
    };
    let Some(bytes) = bytes else {
        return Ok(ActivityMeta::default());
    };
    decode_activity_meta(&bytes)
        .map_err(|err| MetaReadError::Corrupt(CorruptMetaError::Decode(err)))
}

async fn write_meta_raw(kv: &KvStore, meta: &ActivityMeta) -> Result<(), ActivityStoreError> {
    kv.write(
        PRIMARY,
        ACTIVITY_META_SECONDARY,
        ACTIVITY_CHECKPOINT_KEY,
        encode_activity_meta(meta),
    )
    .await
    .map_err(|source| {
        ActivityStoreError::Kv(kv_io(
            KvOperation::Write {
                primary: PRIMARY.to_string(),
                secondary: ACTIVITY_META_SECONDARY.to_string(),
                key: ACTIVITY_CHECKPOINT_KEY.to_string(),
            },
            source,
        ))
    })
}

enum ScannedKey {
    Corrupt,
    Entry(IndexedEntry),
    Missing,
}

async fn scan_one_key(kv: &KvStore, key: &str) -> Result<ScannedKey, ActivityStoreError> {
    let Ok(id) = key.parse::<ActivityId>() else {
        log::warn!("passing over invalid activity key {PRIMARY}/{ACTIVITY_SECONDARY}/{key}");
        return Ok(ScannedKey::Corrupt);
    };
    let bytes = match kv.read_optional(PRIMARY, ACTIVITY_SECONDARY, key).await {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return Ok(ScannedKey::Missing),
        Err(source) if source.kind() == io::ErrorKind::InvalidData => {
            log::warn!(
                "passing over unreadable activity record {PRIMARY}/{ACTIVITY_SECONDARY}/{key}: {source}"
            );
            return Ok(ScannedKey::Corrupt);
        }
        Err(source) => {
            return Err(ActivityStoreError::Kv(kv_io(
                KvOperation::Read {
                    primary: PRIMARY.to_string(),
                    secondary: ACTIVITY_SECONDARY.to_string(),
                    key: key.to_string(),
                },
                source,
            )));
        }
    };
    let entry = match decode_activity_entry(id, &bytes) {
        Ok(entry) => entry,
        Err(source) => {
            log::warn!(
                "passing over corrupt activity record {PRIMARY}/{ACTIVITY_SECONDARY}/{key}: {source}"
            );
            return Ok(ScannedKey::Corrupt);
        }
    };
    let delta = match entry.net_delta() {
        Ok(delta) => delta,
        Err(source) => {
            log::warn!(
                "passing over activity record {PRIMARY}/{ACTIVITY_SECONDARY}/{key} with overflowing delta: {source}"
            );
            return Ok(ScannedKey::Corrupt);
        }
    };
    Ok(ScannedKey::Entry(IndexedEntry { delta, entry }))
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::time::Duration;

    use tender_ldk_engine::lightning::util::persist::{
        KVStore, KVStoreSync, PaginatedKVStore, PaginatedKVStoreSync, PaginatedListResponse,
    };

    use tender_core::activity::accounting_residual;

    use super::*;

    fn txid(byte: u8) -> Txid {
        Txid::from_byte_array([byte; 32])
    }

    fn channel_id(byte: u8) -> ChannelId {
        ChannelId([byte; 32])
    }

    fn payment_id(byte: u8) -> PaymentId {
        PaymentId([byte; 32])
    }

    fn payment_hash(byte: u8) -> PaymentHash {
        PaymentHash([byte; 32])
    }

    fn onchain_send_id(byte: u8) -> OnchainSendId {
        OnchainSendId([byte; 32])
    }

    fn lr_entry(seq: u64, amount_msat: u64) -> ActivityEntry {
        let mut raw = [0_u8; 32];
        raw[..8].copy_from_slice(&seq.to_be_bytes());
        ActivityEntry {
            created_at_secs: 1_700_000_000 + seq,
            finalized: true,
            kind: ActivityKind::LnReceive {
                amount: Msat(amount_msat),
                fee: Msat(0),
                payment_hash: PaymentHash(raw),
                payment_id: PaymentId(raw),
            },
        }
    }

    fn block_on<F: Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    /// A store whose activity reads overlap and end out of order, counting how many run at once.
    #[derive(Default)]
    struct OverlappingReads {
        memory: std::sync::Arc<crate::kv::Memory>,
        running: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        most_running: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        started: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        finished: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl KVStore for OverlappingReads {
        fn read(
            &self,
            primary: &str,
            secondary: &str,
            key: &str,
        ) -> impl Future<Output = Result<Vec<u8>, io::Error>> + 'static + Send {
            let read = KVStoreSync::read(&*self.memory, primary, secondary, key);
            let counts = (secondary == ACTIVITY_SECONDARY).then(|| {
                (
                    self.running.clone(),
                    self.most_running.clone(),
                    self.started.clone(),
                    self.finished.clone(),
                )
            });
            async move {
                if let Some((running, most_running, started, finished)) = counts {
                    most_running
                        .fetch_max(running.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                    let nth = started.fetch_add(1, Ordering::SeqCst);
                    let done = finished.load(Ordering::SeqCst);
                    assert!(
                        done >= nth / 8 * 8,
                        "read {nth} began after only {done} ended"
                    );
                    tokio::time::sleep(Duration::from_millis(40 - 2 * (nth as u64 % 8))).await;
                    running.fetch_sub(1, Ordering::SeqCst);
                    finished.fetch_add(1, Ordering::SeqCst);
                }
                read
            }
        }

        fn write(
            &self,
            primary: &str,
            secondary: &str,
            key: &str,
            buf: Vec<u8>,
        ) -> impl Future<Output = Result<(), io::Error>> + 'static + Send {
            std::future::ready(KVStoreSync::write(
                &*self.memory,
                primary,
                secondary,
                key,
                buf,
            ))
        }

        fn remove(
            &self,
            primary: &str,
            secondary: &str,
            key: &str,
            lazy: bool,
        ) -> impl Future<Output = Result<(), io::Error>> + 'static + Send {
            std::future::ready(KVStoreSync::remove(
                &*self.memory,
                primary,
                secondary,
                key,
                lazy,
            ))
        }

        fn list(
            &self,
            primary: &str,
            secondary: &str,
        ) -> impl Future<Output = Result<Vec<String>, io::Error>> + 'static + Send {
            std::future::ready(KVStoreSync::list(&*self.memory, primary, secondary))
        }
    }

    /// Lists every key in one page, newest first.
    impl PaginatedKVStore for OverlappingReads {
        fn list_paginated(
            &self,
            primary: &str,
            secondary: &str,
            mut token: Option<PageToken>,
        ) -> impl Future<Output = Result<PaginatedListResponse, io::Error>> + 'static + Send
        {
            let mut keys = Vec::new();
            let listed = loop {
                let page =
                    PaginatedKVStoreSync::list_paginated(&*self.memory, primary, secondary, token);
                match page {
                    Ok(page) => {
                        keys.extend(page.keys);
                        token = page.next_page_token;
                        if token.is_none() {
                            break Ok(PaginatedListResponse {
                                keys,
                                next_page_token: None,
                            });
                        }
                    }
                    Err(error) => break Err(error),
                }
            };
            std::future::ready(listed)
        }
    }

    impl tender_ldk_engine::io::BatchKVStore for OverlappingReads {
        fn write_batch(
            &self,
            ops: Vec<tender_ldk_engine::io::BatchOp>,
        ) -> impl Future<Output = io::Result<()>> + 'static + Send {
            std::future::ready(tender_ldk_engine::io::BatchKVStoreSync::write_batch(
                &*self.memory,
                ops,
            ))
        }
    }

    #[test]
    fn a_page_is_read_eight_entries_at_a_time_and_kept_in_the_listed_order() {
        let store = OverlappingReads::default();
        let most_running = store.most_running.clone();
        let (started, finished) = (store.started.clone(), store.finished.clone());
        let (_, kv) = crate::kv::SharedStore::pair(store);
        block_on(async {
            let activity = ActivityStore::new(kv);
            for seq in 1..=20 {
                activity.upsert_entry(lr_entry(seq, 1_000)).await.unwrap();
            }
            for counter in [&most_running, &started, &finished] {
                counter.store(0, Ordering::SeqCst);
            }
            let page = activity.read_page(None, &Handle::current()).await.unwrap();
            let listed: Vec<ActivityEntry> = page
                .entries
                .into_iter()
                .map(|entry| match entry {
                    ActivityPageEntry::Entry(entry) => entry,
                    problem @ ActivityPageEntry::Problem { .. } => panic!("{problem:?}"),
                })
                .collect();
            let newest_first: Vec<ActivityEntry> =
                (1..=20).rev().map(|seq| lr_entry(seq, 1_000)).collect();
            assert_eq!(listed, newest_first);
            assert_eq!(most_running.load(Ordering::SeqCst), 8);
        });
    }

    #[test]
    fn reading_an_undecryptable_entry_is_a_corrupt_entry() {
        let id = ActivityId::LnSend(payment_id(1));
        let kv = crate::kv::kv_failing_reads(
            std::sync::Arc::new(crate::kv::Memory::default()),
            ACTIVITY_SECONDARY,
            io::ErrorKind::InvalidData,
        );
        let read = block_on(ActivityStore::new(kv).read_entry(id));
        assert!(matches!(
            read,
            Err(ActivityStoreError::CorruptEntry { id: found, source })
                if found == id && matches!(*source, CorruptRowError::UnreadableValue(_))
        ));
    }

    fn assert_round_trips(entries: Vec<ActivityEntry>) {
        for entry in entries {
            let encoded = encode_activity_entry(&entry);
            let decoded = decode_activity_entry(entry.id(), &encoded).unwrap();
            assert_eq!(decoded, entry);
        }
    }

    #[test]
    fn activity_entry_round_trips_simple_variants() {
        assert_round_trips(vec![
            ActivityEntry {
                created_at_secs: 10,
                finalized: false,
                kind: ActivityKind::AnchorBump {
                    channel_id: None,
                    confirmations: 0,
                    fee: None,
                    is_canonical: true,
                    status: OnchainActivityStatus::Unconfirmed,
                    txid: txid(1),
                },
            },
            ActivityEntry {
                created_at_secs: 11,
                finalized: true,
                kind: ActivityKind::AnchorBump {
                    channel_id: Some(channel_id(2)),
                    confirmations: 6,
                    fee: Some(Msat(240_000)),
                    is_canonical: false,
                    status: OnchainActivityStatus::Confirmed,
                    txid: txid(2),
                },
            },
            ActivityEntry {
                created_at_secs: 12,
                finalized: true,
                kind: ActivityKind::AnchorBump {
                    channel_id: Some(channel_id(3)),
                    confirmations: 0,
                    fee: Some(Msat(150_000)),
                    is_canonical: false,
                    status: OnchainActivityStatus::Conflicted,
                    txid: txid(3),
                },
            },
            ActivityEntry {
                created_at_secs: 13,
                finalized: true,
                kind: ActivityKind::LnReceive {
                    amount: Msat(500_000),
                    fee: Msat(1_250),
                    payment_hash: payment_hash(4),
                    payment_id: payment_id(4),
                },
            },
            ActivityEntry {
                created_at_secs: 14,
                finalized: false,
                kind: ActivityKind::OnchainDeposit {
                    amount: Msat(1_000_000),
                    confirmations: 1,
                    in_balance: true,
                    payment_id: payment_id(5),
                    status: OnchainActivityStatus::Unconfirmed,
                    txid: txid(5),
                },
            },
            ActivityEntry {
                created_at_secs: 15,
                finalized: true,
                kind: ActivityKind::OnchainDeposit {
                    amount: Msat(2_000_000),
                    confirmations: 0,
                    in_balance: false,
                    payment_id: payment_id(6),
                    status: OnchainActivityStatus::Conflicted,
                    txid: txid(6),
                },
            },
            ActivityEntry {
                created_at_secs: 16,
                finalized: true,
                kind: ActivityKind::Unattributed {
                    delta: SignedMsat(i128::MIN / 2),
                    episode: UnattributedId(1),
                },
            },
            ActivityEntry {
                created_at_secs: 17,
                finalized: true,
                kind: ActivityKind::Unattributed {
                    delta: SignedMsat(i128::MAX / 2),
                    episode: UnattributedId(u64::MAX),
                },
            },
        ]);
    }

    #[test]
    fn activity_entry_round_trips_channel_close_variants() {
        let entries = [
            ClosingType::Cooperative {
                channel_balance: Some(Msat(1_234_567)),
            },
            ClosingType::Cooperative {
                channel_balance: None,
            },
            ClosingType::LocalForce,
            ClosingType::Other,
            ClosingType::RemoteForce,
            ClosingType::Revoked,
        ]
        .into_iter()
        .enumerate()
        .map(|(idx, closing_type)| {
            let tag = u8::try_from(idx).unwrap() + 20;
            ActivityEntry {
                created_at_secs: 20 + u64::from(tag),
                finalized: idx % 2 == 0,
                kind: ActivityKind::ChannelClose {
                    channel_id: channel_id(tag),
                    claimed: SignedMsat(-1000 + i128::from(tag)),
                    closing_type,
                    fee: (idx % 2 == 0).then_some(Msat(5_000)),
                    funding_txo: (idx % 2 == 1).then_some(OutPoint {
                        txid: txid(tag),
                        vout: 1,
                    }),
                    status: if idx % 2 == 0 {
                        CloseActivityStatus::Settled
                    } else {
                        CloseActivityStatus::Closing
                    },
                    unlock_height: (idx % 2 == 1).then_some(840_000),
                },
            }
        })
        .collect();
        assert_round_trips(entries);
    }

    #[test]
    fn activity_entry_round_trips_ln_send_variants() {
        let mut entries = vec![
            ActivityEntry {
                created_at_secs: 160,
                finalized: false,
                kind: ActivityKind::LnSend {
                    amount: Msat(10_000),
                    failure: None,
                    fee: None,
                    payment_hash: Some(payment_hash(59)),
                    payment_id: payment_id(59),
                    status: LnSendActivityStatus::Pending,
                },
            },
            ActivityEntry {
                created_at_secs: 161,
                finalized: true,
                kind: ActivityKind::LnSend {
                    amount: Msat(10_000),
                    failure: None,
                    fee: Some(Msat(250)),
                    payment_hash: Some(payment_hash(60)),
                    payment_id: payment_id(60),
                    status: LnSendActivityStatus::Settled,
                },
            },
        ];
        for (idx, failure) in [
            SendFailure::BlindedPathCreationFailed,
            SendFailure::InvoiceRequestExpired,
            SendFailure::InvoiceRequestRejected,
            SendFailure::PaymentExpired,
            SendFailure::RecipientRejected,
            SendFailure::RetriesExhausted,
            SendFailure::RouteNotFound,
            SendFailure::UnexpectedError,
            SendFailure::Unknown,
            SendFailure::UnknownRequiredFeatures,
            SendFailure::UserAbandoned,
        ]
        .into_iter()
        .enumerate()
        {
            let tag = u8::try_from(idx).unwrap() + 40;
            entries.push(ActivityEntry {
                created_at_secs: 100 + u64::from(tag),
                finalized: false,
                kind: ActivityKind::LnSend {
                    amount: Msat(10_000),
                    failure: Some(failure),
                    fee: None,
                    payment_hash: Some(payment_hash(tag)),
                    payment_id: payment_id(tag),
                    status: LnSendActivityStatus::Failed,
                },
            });
        }
        assert_round_trips(entries);
    }

    #[test]
    fn activity_entry_round_trips_onchain_send_and_splice_variants() {
        let mut entries = Vec::new();
        for (idx, status) in [
            OnchainSendActivityStatus::Confirmed,
            OnchainSendActivityStatus::Confirming,
            OnchainSendActivityStatus::Conflicted,
            OnchainSendActivityStatus::Failed,
            OnchainSendActivityStatus::Negotiating,
        ]
        .into_iter()
        .enumerate()
        {
            let tag = u8::try_from(idx).unwrap() + 70;
            let finalized = matches!(
                status,
                OnchainSendActivityStatus::Confirmed
                    | OnchainSendActivityStatus::Conflicted
                    | OnchainSendActivityStatus::Failed
            );
            entries.push(ActivityEntry {
                created_at_secs: 200 + u64::from(tag),
                finalized,
                kind: ActivityKind::OnchainSend {
                    address: "bcrt1qexampleaddress000000000000000000000".to_string(),
                    amount: Some(Msat(50_000)),
                    confirmations: if finalized { 6 } else { 0 },
                    fee: Some(Msat(1_000)),
                    id: onchain_send_id(tag),
                    is_canonical: true,
                    returned_to_wallet: Msat(5_000),
                    status,
                    txid: (idx % 2 == 0).then_some(txid(tag)),
                },
            });
        }
        for (idx, status) in [
            SpliceInActivityStatus::Confirmed,
            SpliceInActivityStatus::Conflicted,
            SpliceInActivityStatus::Failed,
            SpliceInActivityStatus::Unconfirmed,
        ]
        .into_iter()
        .enumerate()
        {
            let finalized = !matches!(status, SpliceInActivityStatus::Unconfirmed);
            entries.push(ActivityEntry {
                created_at_secs: 300 + u64::try_from(idx).unwrap(),
                finalized,
                kind: ActivityKind::SpliceIn {
                    added: Msat(100_000),
                    confirmations: if finalized { 6 } else { 0 },
                    fee: Msat(500),
                    status,
                    txid: (idx % 2 == 0).then_some(txid(90 + u8::try_from(idx).unwrap())),
                    user_splice_id: UserSpliceId(u128::try_from(idx).unwrap() + 1),
                },
            });
        }
        assert_round_trips(entries);
    }

    #[test]
    fn activity_meta_round_trips_idle_and_pending_delete() {
        let idle_none = ActivityMeta::default();
        assert_eq!(
            decode_activity_meta(&encode_activity_meta(&idle_none)),
            Ok(idle_none)
        );

        let idle_some = ActivityMeta {
            opening_balance: Some(SignedMsat(-123)),
            checkpoint_balance: SignedMsat(456_789),
            checkpoint_count: 10,
            updated_at_secs: 1_700_000_050,
            pending_delete: BTreeMap::new(),
        };
        assert_eq!(
            decode_activity_meta(&encode_activity_meta(&idle_some)),
            Ok(idle_some)
        );

        let mut pending_delete = BTreeMap::new();
        pending_delete.insert(ActivityId::LnReceive(payment_id(1)), SignedMsat(50_000));
        pending_delete.insert(ActivityId::LnSend(payment_id(2)), SignedMsat(-10_250));
        pending_delete.insert(ActivityId::ChannelClose(channel_id(3)), SignedMsat(-2_000));
        pending_delete.insert(ActivityId::Unattributed(UnattributedId(4)), SignedMsat(77));
        let pending = ActivityMeta {
            opening_balance: Some(SignedMsat(1_000_000)),
            checkpoint_balance: SignedMsat(37_827),
            checkpoint_count: 4,
            updated_at_secs: 1_700_000_999,
            pending_delete,
        };
        assert_eq!(
            decode_activity_meta(&encode_activity_meta(&pending)),
            Ok(pending)
        );
    }

    /// A send as version 1 wrote it: one field for both its hash and its id.
    fn version_1_send(hash: PaymentHash) -> Vec<u8> {
        let mut bytes = vec![1, 3];
        bytes.extend_from_slice(&60_u64.to_be_bytes());
        bytes.push(1);
        bytes.extend_from_slice(&10_000_u64.to_be_bytes());
        bytes.push(0);
        bytes.push(1);
        bytes.extend_from_slice(&250_u64.to_be_bytes());
        bytes.extend_from_slice(&hash.0);
        bytes.push(2);
        bytes
    }

    fn settled_send(payment_hash: Option<PaymentHash>, payment_id: PaymentId) -> ActivityEntry {
        ActivityEntry {
            created_at_secs: 60,
            finalized: true,
            kind: ActivityKind::LnSend {
                amount: Msat(10_000),
                failure: None,
                fee: Some(Msat(250)),
                payment_hash,
                payment_id,
                status: LnSendActivityStatus::Settled,
            },
        }
    }

    #[test]
    fn a_version_1_send_reads_beside_version_2_sends_and_is_not_rewritten() {
        let old = settled_send(Some(payment_hash(0x11)), payment_id(0x11));
        let old_bytes = version_1_send(payment_hash(0x11));
        let bolt12 = settled_send(Some(payment_hash(0x12)), payment_id(0x13));
        let unhashed = settled_send(None, payment_id(0x14));
        let kv = KvStore::in_memory();
        block_on(async {
            for (entry, bytes) in [
                (&old, old_bytes.clone()),
                (&bolt12, encode_activity_entry(&bolt12)),
                (&unhashed, encode_activity_entry(&unhashed)),
            ] {
                kv.write(PRIMARY, ACTIVITY_SECONDARY, &entry.id().to_string(), bytes)
                    .await
                    .unwrap();
            }
            let store = ActivityStore::new(kv.clone());
            store.run_index_scan().await.unwrap();
            for entry in [&old, &bolt12, &unhashed] {
                assert_eq!(
                    store.read_entry(entry.id()).await.unwrap().as_ref(),
                    Some(entry)
                );
            }
            let key = old.id().to_string();
            assert_eq!(key, format!("ls_{}", "11".repeat(32)));
            assert_eq!(
                kv.read_optional(PRIMARY, ACTIVITY_SECONDARY, &key)
                    .await
                    .unwrap(),
                Some(old_bytes)
            );
        });
        assert_eq!(encode_activity_entry(&old)[0], 2);
    }

    #[test]
    fn a_send_with_an_invalid_hash_flag_is_refused() {
        let entry = settled_send(None, payment_id(0x15));
        let mut bytes = encode_activity_entry(&entry);
        let flag = bytes.len() - 34;
        assert_eq!(bytes[flag], 0);
        bytes[flag] = 2;
        assert_eq!(
            decode_activity_entry(entry.id(), &bytes),
            Err(ActivityDecodeError::InvalidTag {
                field: ActivityTagField::PaymentHashOption,
                tag: 2,
            })
        );
    }

    #[test]
    fn activity_metadata_stays_at_version_1() {
        let close_txs = ChannelCloseTxs {
            close_txid: None,
            settled_at_height: Some(7),
            txs: BTreeMap::new(),
        };
        let meta = ActivityMeta::default();
        let meta_bytes = encode_activity_meta(&meta);
        let close_bytes = encode_channel_close_txs(&close_txs);
        assert_eq!((meta_bytes[0], close_bytes[0]), (1, 1));
        assert_eq!(decode_activity_meta(&meta_bytes), Ok(meta));
        assert_eq!(decode_channel_close_txs(&close_bytes), Ok(close_txs));
        let newer = ActivityDecodeError::UnsupportedVersion { found: 2, known: 1 };
        for mut bytes in [meta_bytes, close_bytes] {
            bytes[0] = 2;
            assert_eq!(decode_activity_meta(&bytes), Err(newer.clone()));
            assert_eq!(decode_channel_close_txs(&bytes), Err(newer.clone()));
        }
    }

    #[test]
    fn entry_decoder_rejects_corrupt_bytes_and_invalid_invariants() {
        let lr = lr_entry(1, 50_000);
        let valid_lr = encode_activity_entry(&lr);

        assert_eq!(
            decode_activity_entry(lr.id(), &[]),
            Err(ActivityDecodeError::Empty)
        );
        for bad_version in [0_u8, 3_u8] {
            let mut bytes = valid_lr.clone();
            bytes[0] = bad_version;
            assert_eq!(
                decode_activity_entry(lr.id(), &bytes),
                Err(ActivityDecodeError::UnsupportedVersion {
                    found: bad_version,
                    known: 2,
                })
            );
        }
        assert!(matches!(
            decode_activity_entry(lr.id(), &valid_lr[..valid_lr.len() - 1]),
            Err(ActivityDecodeError::Truncated { .. })
        ));
        let mut trailing = valid_lr.clone();
        trailing.push(0x99);
        assert_eq!(
            decode_activity_entry(lr.id(), &trailing),
            Err(ActivityDecodeError::TrailingBytes { count: 1 })
        );
        assert_eq!(
            decode_activity_entry(lr_entry(2, 50_000).id(), &valid_lr),
            Err(ActivityDecodeError::MismatchedId {
                expected: lr_entry(2, 50_000).id(),
                recorded: lr.id(),
            })
        );

        let mut bad_kind = valid_lr.clone();
        bad_kind[1] = 8;
        assert_eq!(
            decode_activity_entry(lr.id(), &bad_kind),
            Err(ActivityDecodeError::InvalidTag {
                field: ActivityTagField::Kind,
                tag: 8,
            })
        );

        let mut bad_finalized = valid_lr;
        bad_finalized[10] = 2;
        assert_eq!(
            decode_activity_entry(lr.id(), &bad_finalized),
            Err(ActivityDecodeError::InvalidTag {
                field: ActivityTagField::Finalized,
                tag: 2,
            })
        );

        let mut finalized_pending = encode_activity_entry(&ActivityEntry {
            created_at_secs: 5,
            finalized: false,
            kind: ActivityKind::LnSend {
                amount: Msat(1_000),
                failure: None,
                fee: None,
                payment_hash: Some(payment_hash(9)),
                payment_id: payment_id(9),
                status: LnSendActivityStatus::Pending,
            },
        });
        finalized_pending[10] = 1;
        assert_eq!(
            decode_activity_entry(ActivityId::LnSend(payment_id(9)), &finalized_pending),
            Err(ActivityDecodeError::FinalizedPending {
                id: ActivityId::LnSend(payment_id(9)),
            })
        );

        let mut bad_utf8_addr = vec![1, 5];
        bad_utf8_addr.extend_from_slice(&0_u64.to_be_bytes());
        bad_utf8_addr.push(0);
        bad_utf8_addr.extend_from_slice(&2_u64.to_be_bytes());
        bad_utf8_addr.extend_from_slice(&[0xff, 0xfe]);
        assert_eq!(
            decode_activity_entry(ActivityId::OnchainSend(onchain_send_id(1)), &bad_utf8_addr),
            Err(ActivityDecodeError::NotUtf8)
        );

        let mut unknown_failure = vec![1, 3];
        unknown_failure.extend_from_slice(&0_u64.to_be_bytes());
        unknown_failure.push(0);
        unknown_failure.extend_from_slice(&1_000_u64.to_be_bytes());
        unknown_failure.push(1);
        unknown_failure.extend_from_slice(&(b"bogus".len() as u64).to_be_bytes());
        unknown_failure.extend_from_slice(b"bogus");
        unknown_failure.push(0);
        unknown_failure.extend_from_slice(&[0x11; 32]);
        unknown_failure.push(0);
        assert!(matches!(
            decode_activity_entry(ActivityId::LnSend(PaymentId([0x11; 32])), &unknown_failure),
            Err(ActivityDecodeError::UnknownSendFailure(NotSendFailure(code))) if code == "bogus"
        ));
    }

    #[test]
    fn channel_close_rejects_invalid_channel_balance_option_tag() {
        let id = ActivityId::ChannelClose(channel_id(0x33));
        let mut bytes = encode_activity_entry(&ActivityEntry {
            created_at_secs: 1,
            finalized: true,
            kind: ActivityKind::ChannelClose {
                channel_id: channel_id(0x33),
                claimed: SignedMsat(10_000),
                closing_type: ClosingType::Cooperative {
                    channel_balance: Some(Msat(12_000)),
                },
                fee: Some(Msat(500)),
                funding_txo: None,
                status: CloseActivityStatus::Settled,
                unlock_height: None,
            },
        });
        // header (11) + channel_id (32) + claimed (16) + closing_type tag (1) = 60
        bytes[60] = 2;
        assert_eq!(
            decode_activity_entry(id, &bytes),
            Err(ActivityDecodeError::InvalidTag {
                field: ActivityTagField::ChannelBalanceOption,
                tag: 2,
            })
        );
    }

    #[test]
    fn meta_decoder_rejects_corrupt_bytes_and_invalid_invariants() {
        let id = ActivityId::Unattributed(UnattributedId(1));
        let key = id.to_string();
        let mut meta_bytes = vec![1, 0];
        meta_bytes.extend_from_slice(&0_i128.to_be_bytes());
        meta_bytes.extend_from_slice(&1_u64.to_be_bytes());
        meta_bytes.extend_from_slice(&0_u64.to_be_bytes());
        meta_bytes.extend_from_slice(&2_u64.to_be_bytes());
        for _ in 0..2 {
            push_string(&mut meta_bytes, &key);
            meta_bytes.extend_from_slice(&1_i128.to_be_bytes());
        }
        assert_eq!(
            decode_activity_meta(&meta_bytes),
            Err(ActivityDecodeError::DuplicatePendingDelete { id })
        );

        let mut too_many = vec![1, 0];
        too_many.extend_from_slice(&0_i128.to_be_bytes());
        too_many.extend_from_slice(&0_u64.to_be_bytes());
        too_many.extend_from_slice(&0_u64.to_be_bytes());
        too_many.extend_from_slice(&1_u64.to_be_bytes());
        push_string(&mut too_many, &key);
        too_many.extend_from_slice(&1_i128.to_be_bytes());
        assert_eq!(
            decode_activity_meta(&too_many),
            Err(ActivityDecodeError::PendingDeleteExceedsCheckpointCount {
                checkpoint_count: 0,
                pending_count: 1,
            })
        );

        let mut bad_meta_key = vec![1, 0];
        bad_meta_key.extend_from_slice(&0_i128.to_be_bytes());
        bad_meta_key.extend_from_slice(&1_u64.to_be_bytes());
        bad_meta_key.extend_from_slice(&0_u64.to_be_bytes());
        bad_meta_key.extend_from_slice(&1_u64.to_be_bytes());
        push_string(&mut bad_meta_key, "xx_bad");
        bad_meta_key.extend_from_slice(&0_i128.to_be_bytes());
        assert!(matches!(
            decode_activity_meta(&bad_meta_key),
            Err(ActivityDecodeError::InvalidActivityId(_))
        ));

        let mut meta_trailing = encode_activity_meta(&ActivityMeta::default());
        meta_trailing.push(1);
        assert_eq!(
            decode_activity_meta(&meta_trailing),
            Err(ActivityDecodeError::TrailingBytes { count: 1 })
        );
    }

    #[cfg(feature = "storage-sqlite")]
    mod sqlite_tests {
        use std::sync::Mutex as StdMutex;

        use tender_core::network::Network;
        use tender_ldk_engine::io::sqlite_store::{
            KV_TABLE_NAME, SQLITE_DB_FILE_NAME, SqliteStore,
        };
        use tender_ldk_engine::lightning::util::persist::{
            KVStore, PaginatedKVStore, PaginatedListResponse,
        };
        use tokio::sync::Notify;

        use super::*;
        use crate::kv::{
            Capacity, META_SECONDARY, OpenInvoice, SCHEMA_VERSION_KEY, SchemaVersion, SharedStore,
            init_schema,
        };
        use crate::temp_data_dir::TempDataDir;

        #[derive(Clone, Debug, Eq, PartialEq)]
        enum TraceOp {
            ListPage(String, String),
            Read(String, String, String),
            Remove(String, String, String),
            Write(String, String, String),
        }

        struct FaultState {
            fail_list_at: Option<usize>,
            fail_read_invalid_data: Option<(String, String, String)>,
            fail_read_io: Option<(String, String, String)>,
            fail_remove_at: Option<usize>,
            fail_write_after_commit_key: Option<(String, String, String)>,
            fail_write_key: Option<(String, String, String)>,
            list_calls: usize,
            pause_list_at: Option<usize>,
            remove_calls: usize,
            trace: Vec<TraceOp>,
        }

        struct FaultingStore<S> {
            inner: S,
            list_entered: Arc<Notify>,
            list_release: Arc<Notify>,
            state: Arc<StdMutex<FaultState>>,
        }

        impl<S> FaultingStore<S> {
            fn new(inner: S) -> (Self, Arc<StdMutex<FaultState>>, Arc<Notify>, Arc<Notify>) {
                let state = Arc::new(StdMutex::new(FaultState {
                    fail_list_at: None,
                    fail_read_invalid_data: None,
                    fail_read_io: None,
                    fail_remove_at: None,
                    fail_write_after_commit_key: None,
                    fail_write_key: None,
                    list_calls: 0,
                    pause_list_at: None,
                    remove_calls: 0,
                    trace: Vec::new(),
                }));
                let list_entered = Arc::new(Notify::new());
                let list_release = Arc::new(Notify::new());
                (
                    Self {
                        inner,
                        list_entered: Arc::clone(&list_entered),
                        list_release: Arc::clone(&list_release),
                        state: Arc::clone(&state),
                    },
                    state,
                    list_entered,
                    list_release,
                )
            }
        }

        impl<S: KVStore> KVStore for FaultingStore<S> {
            fn read(
                &self,
                primary: &str,
                secondary: &str,
                key: &str,
            ) -> impl Future<Output = Result<Vec<u8>, io::Error>> + 'static + Send {
                let (invalid_data, io_fail) = {
                    let mut st = self.state.lock().unwrap();
                    st.trace
                        .push(TraceOp::Read(primary.into(), secondary.into(), key.into()));
                    let target = (primary.to_string(), secondary.to_string(), key.to_string());
                    let inv = st.fail_read_invalid_data.as_ref() == Some(&target);
                    let io_f = st.fail_read_io.as_ref() == Some(&target);
                    (inv, io_f)
                };
                if invalid_data {
                    return Box::pin(std::future::ready(Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "simulated decrypt failure",
                    ))))
                        as std::pin::Pin<
                            Box<dyn Future<Output = Result<Vec<u8>, io::Error>> + Send>,
                        >;
                }
                if io_fail {
                    return Box::pin(std::future::ready(Err(io::Error::new(
                        io::ErrorKind::Other,
                        "simulated read outage",
                    ))));
                }
                Box::pin(self.inner.read(primary, secondary, key))
            }

            fn write(
                &self,
                primary: &str,
                secondary: &str,
                key: &str,
                buf: Vec<u8>,
            ) -> impl Future<Output = Result<(), io::Error>> + 'static + Send {
                let (fail, fail_after_commit) = {
                    let mut st = self.state.lock().unwrap();
                    st.trace
                        .push(TraceOp::Write(primary.into(), secondary.into(), key.into()));
                    let target = (primary.to_string(), secondary.to_string(), key.to_string());
                    let fail = st.fail_write_key.as_ref() == Some(&target);
                    let fail_after = st.fail_write_after_commit_key.as_ref() == Some(&target);
                    if fail_after {
                        st.fail_write_after_commit_key = None;
                    }
                    (fail, fail_after)
                };
                if fail {
                    return Box::pin(std::future::ready(Err(io::Error::new(
                        io::ErrorKind::Other,
                        "simulated write failure",
                    ))))
                        as std::pin::Pin<Box<dyn Future<Output = Result<(), io::Error>> + Send>>;
                }
                let inner_fut = self.inner.write(primary, secondary, key, buf);
                Box::pin(async move {
                    inner_fut.await?;
                    if fail_after_commit {
                        return Err(io::Error::new(
                            io::ErrorKind::Other,
                            "simulated error after durable commit",
                        ));
                    }
                    Ok(())
                })
            }

            fn remove(
                &self,
                primary: &str,
                secondary: &str,
                key: &str,
                lazy: bool,
            ) -> impl Future<Output = Result<(), io::Error>> + 'static + Send {
                let fail = {
                    let mut st = self.state.lock().unwrap();
                    st.remove_calls += 1;
                    st.trace.push(TraceOp::Remove(
                        primary.into(),
                        secondary.into(),
                        key.into(),
                    ));
                    st.fail_remove_at == Some(st.remove_calls)
                };
                if fail {
                    return Box::pin(std::future::ready(Err(io::Error::new(
                        io::ErrorKind::Other,
                        "simulated crash during remove",
                    ))))
                        as std::pin::Pin<Box<dyn Future<Output = Result<(), io::Error>> + Send>>;
                }
                Box::pin(self.inner.remove(primary, secondary, key, lazy))
            }

            fn list(
                &self,
                primary: &str,
                secondary: &str,
            ) -> impl Future<Output = Result<Vec<String>, io::Error>> + 'static + Send {
                self.inner.list(primary, secondary)
            }
        }

        impl<S: PaginatedKVStore> PaginatedKVStore for FaultingStore<S> {
            fn list_paginated(
                &self,
                primary: &str,
                secondary: &str,
                page_token: Option<PageToken>,
            ) -> impl Future<Output = Result<PaginatedListResponse, io::Error>> + 'static + Send
            {
                let (fail, pause) = {
                    let mut st = self.state.lock().unwrap();
                    st.list_calls += 1;
                    st.trace
                        .push(TraceOp::ListPage(primary.into(), secondary.into()));
                    let fail = st.fail_list_at == Some(st.list_calls);
                    let pause = st.pause_list_at == Some(st.list_calls);
                    if pause {
                        st.pause_list_at = None;
                    }
                    (fail, pause)
                };
                let inner_fut = self.inner.list_paginated(primary, secondary, page_token);
                let entered = Arc::clone(&self.list_entered);
                let release = Arc::clone(&self.list_release);
                async move {
                    if pause {
                        entered.notify_one();
                        release.notified().await;
                    }
                    if fail {
                        return Err(io::Error::new(
                            io::ErrorKind::Other,
                            "simulated list_paginated failure",
                        ));
                    }
                    inner_fut.await
                }
            }
        }

        impl<S: tender_ldk_engine::io::BatchKVStore> tender_ldk_engine::io::BatchKVStore
            for FaultingStore<S>
        {
            fn write_batch(
                &self,
                ops: Vec<tender_ldk_engine::io::BatchOp>,
            ) -> impl Future<Output = io::Result<()>> + 'static + Send {
                let (fail_before, fail_after_commit) = {
                    let mut st = self.state.lock().unwrap();
                    let mut fail_before = false;
                    let mut fail_after = false;
                    for op in &ops {
                        match op {
                            tender_ldk_engine::io::BatchOp::Put {
                                primary_namespace,
                                secondary_namespace,
                                key,
                                ..
                            } => {
                                st.trace.push(TraceOp::Write(
                                    primary_namespace.clone(),
                                    secondary_namespace.clone(),
                                    key.clone(),
                                ));
                                let target = (
                                    primary_namespace.clone(),
                                    secondary_namespace.clone(),
                                    key.clone(),
                                );
                                if st.fail_write_key.as_ref() == Some(&target) {
                                    fail_before = true;
                                }
                                if st.fail_write_after_commit_key.as_ref() == Some(&target) {
                                    st.fail_write_after_commit_key = None;
                                    fail_after = true;
                                }
                            }
                            tender_ldk_engine::io::BatchOp::Remove {
                                primary_namespace,
                                secondary_namespace,
                                key,
                            } => {
                                st.remove_calls += 1;
                                st.trace.push(TraceOp::Remove(
                                    primary_namespace.clone(),
                                    secondary_namespace.clone(),
                                    key.clone(),
                                ));
                                if st.fail_remove_at == Some(st.remove_calls) {
                                    fail_before = true;
                                }
                            }
                        }
                    }
                    (fail_before, fail_after)
                };
                if fail_before {
                    return Box::pin(std::future::ready(Err(io::Error::new(
                        io::ErrorKind::Other,
                        "simulated batch write failure",
                    ))))
                        as std::pin::Pin<Box<dyn Future<Output = io::Result<()>> + Send>>;
                }
                let inner_fut = self.inner.write_batch(ops);
                Box::pin(async move {
                    inner_fut.await?;
                    if fail_after_commit {
                        return Err(io::Error::new(
                            io::ErrorKind::Other,
                            "simulated error after durable commit",
                        ));
                    }
                    Ok(())
                })
            }
        }

        fn open_sqlite(dir: &TempDataDir) -> SqliteStore {
            SqliteStore::new(
                dir.0.as_ref().to_path_buf(),
                Some(SQLITE_DB_FILE_NAME.to_string()),
                Some(KV_TABLE_NAME.to_string()),
            )
            .unwrap()
        }

        fn open_kv(
            dir: &TempDataDir,
        ) -> (KvStore, Arc<StdMutex<FaultState>>, Arc<Notify>, Arc<Notify>) {
            let (wrapped, state, entered, release) = FaultingStore::new(open_sqlite(dir));
            let (_, kv) = SharedStore::pair(wrapped);
            (kv, state, entered, release)
        }

        fn expect_known_sum(sum: EntriesSum) -> SignedMsat {
            match sum {
                EntriesSum::Known(value) => value,
                other => panic!("expected EntriesSum::Known, got {other:?}"),
            }
        }

        async fn set_opening_balance(store: &ActivityStore, balance: SignedMsat) {
            let mut meta = store.read_meta().await.unwrap();
            meta.opening_balance = Some(balance);
            write_meta_raw(&store.kv, &meta).await.unwrap();
            let mut state = store.writer.lock().await;
            state.meta = MetaCache::Loaded(meta);
        }

        #[test]
        fn sqlite_schema_4_upgrades_to_7_and_refuses_schema_8() {
            let dir = TempDataDir::new("activity-schema-v5");
            block_on(async {
                let (kv, _, _, _) = open_kv(&dir);
                let hash = PaymentHash([0x22; 32]);
                let deadline = std::time::Duration::from_secs(1_700_000_000);
                kv.write(
                    PRIMARY,
                    META_SECONDARY,
                    SCHEMA_VERSION_KEY,
                    SchemaVersion {
                        network: Network::Regtest,
                        version: 4,
                    }
                    .encode(),
                )
                .await
                .unwrap();
                kv.write_open_invoice(hash, deadline, Capacity::Bought)
                    .await
                    .unwrap();
                drop(kv);

                let (kv, _, _, _) = open_kv(&dir);
                init_schema(&kv, Network::Regtest, true).await.unwrap();
                let raw_schema = kv
                    .read_optional(PRIMARY, META_SECONDARY, SCHEMA_VERSION_KEY)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    SchemaVersion::decode(&raw_schema),
                    Ok(SchemaVersion {
                        network: Network::Regtest,
                        version: 7,
                    })
                );
                assert_eq!(
                    kv.read_open_invoice(hash).await.unwrap(),
                    Some(OpenInvoice {
                        capacity: Capacity::Bought,
                        deadline,
                    })
                );
                let store = ActivityStore::new(kv.clone());
                assert_eq!(store.read_meta().await.unwrap().opening_balance, None);
                assert_eq!(
                    kv.list(PRIMARY, ACTIVITY_SECONDARY).await.unwrap(),
                    Vec::<String>::new()
                );

                kv.write(
                    PRIMARY,
                    META_SECONDARY,
                    SCHEMA_VERSION_KEY,
                    SchemaVersion {
                        network: Network::Regtest,
                        version: 8,
                    }
                    .encode(),
                )
                .await
                .unwrap();
                assert!(matches!(
                    init_schema(&kv, Network::Regtest, true).await,
                    Err(KvError::NewerSchema { found: 8, known: 7 })
                ));
            });
        }

        /// Seeds a legacy pre-batching Phase 1 checkpoint (`pending_delete` populated on disk and
        /// optionally `already_deleted` rows removed) to test `ResumeDelete` and unpending.
        async fn seed_legacy_phase1_meta(
            store: &ActivityStore,
            cap: MaxActivityEntries,
            now_secs: u64,
            already_deleted: usize,
        ) {
            let mut state = store.writer.lock().await;
            let meta = store.ensure_meta_strict(&mut state).await.unwrap();
            let entries = match &state.scan {
                ScanState::Ready(index) => index.entries_oldest_first(),
                ScanState::Building { .. } => panic!("index must be scanned first"),
            };
            let CheckpointPlan::Prune {
                folded_ids,
                folded_delta,
                phase2_meta,
            } = plan_checkpoint(&meta, cap, &entries, now_secs).unwrap()
            else {
                panic!("expected CheckpointPlan::Prune");
            };
            let pending_delete = folded_ids
                .iter()
                .map(|id| {
                    let entry = entries
                        .iter()
                        .find(|entry| entry.id() == *id)
                        .expect("folded id must exist in entries");
                    let Priced::Known(delta) = entry.net_delta().unwrap() else {
                        panic!("folded entry must have known delta");
                    };
                    (*id, delta)
                })
                .collect();
            let phase1_meta = ActivityMeta {
                pending_delete,
                ..phase2_meta
            };
            write_meta_raw(&store.kv, &phase1_meta).await.unwrap();
            state.meta = MetaCache::Loaded(phase1_meta);
            if let ScanState::Ready(index) = &mut state.scan {
                index.apply_phase1_prune(&folded_ids, folded_delta).unwrap();
            }
            for id in folded_ids.iter().take(already_deleted) {
                store
                    .kv
                    .remove(PRIMARY, ACTIVITY_SECONDARY, &id.to_string())
                    .await
                    .unwrap();
            }
        }

        #[test]
        fn sqlite_crash_between_phase1_and_phase2_resumes_without_double_counting() {
            for already_deleted in [0_usize, 10_usize] {
                let dir = TempDataDir::new(&format!("activity-crash-p2-{already_deleted}"));
                let cap = MaxActivityEntries::new(50).unwrap();
                let total_balance = Msat(60 * 1_000);
                block_on(async {
                    let (kv, state, _, _) = open_kv(&dir);
                    init_schema(&kv, Network::Regtest, false).await.unwrap();
                    let store = ActivityStore::new(kv);
                    for seq in 1..=60_u64 {
                        assert!(matches!(
                            store.upsert_entry(lr_entry(seq, 1_000)).await.unwrap(),
                            UpsertOutcome::Written
                        ));
                    }
                    store.run_index_scan().await.unwrap();
                    set_opening_balance(&store, SignedMsat::ZERO).await;

                    // Atomic prune rollback: failing any remove aborts the entire batch.
                    state.lock().unwrap().fail_remove_at = Some(1);
                    assert!(matches!(
                        store.run_checkpoint_step(cap, 100).await,
                        Err(ActivityStoreError::Kv(_))
                    ));
                    state.lock().unwrap().fail_remove_at = None;
                    let after_rollback = store.read_meta().await.unwrap();
                    assert_eq!(after_rollback.checkpoint_count, 0);
                    assert!(after_rollback.pending_delete.is_empty());
                    store.run_index_scan().await.unwrap();

                    // Legacy Phase 1/2 crash recovery still resumes without double counting.
                    seed_legacy_phase1_meta(&store, cap, 100, already_deleted).await;
                    let snap = store.index_snapshot().await;
                    let meta = snap.meta.unwrap();
                    assert_eq!(meta.checkpoint_count, 50);
                    assert_eq!(meta.checkpoint_balance, SignedMsat(50_000));
                    assert_eq!(meta.pending_delete.len(), 50);
                    assert_eq!(snap.entry_count, 10);
                    assert_eq!(
                        accounting_residual(
                            total_balance,
                            &meta,
                            expect_known_sum(snap.total_entries_sum)
                        )
                        .unwrap(),
                        Some(SignedMsat::ZERO)
                    );
                    drop(store);

                    let (kv, _, _, _) = open_kv(&dir);
                    let store = ActivityStore::new(kv);
                    let disk_meta = store.read_meta().await.unwrap();
                    assert_eq!(disk_meta.pending_delete.len(), 50);
                    assert_eq!(
                        store.resume_pending_delete(200).await.unwrap(),
                        ResumeOutcome::Deleted { count: 50 }
                    );
                    store.run_index_scan().await.unwrap();
                    let snap = store.index_snapshot().await;
                    let meta = snap.meta.unwrap();
                    assert_eq!(meta.checkpoint_count, 50);
                    assert_eq!(meta.checkpoint_balance, SignedMsat(50_000));
                    assert!(meta.pending_delete.is_empty());
                    assert_eq!(snap.entry_count, 10);
                    assert_eq!(
                        accounting_residual(
                            total_balance,
                            &meta,
                            expect_known_sum(snap.total_entries_sum)
                        )
                        .unwrap(),
                        Some(SignedMsat::ZERO)
                    );
                });
            }
        }

        fn assert_meta_written_before_row(trace: &[TraceOp], row_key: &str, after: usize) -> usize {
            let meta_idx = trace
                .iter()
                .enumerate()
                .find(|(idx, op)| {
                    *idx >= after
                        && matches!(
                            op,
                            TraceOp::Write(p, s, k)
                                if p == PRIMARY
                                    && s == ACTIVITY_META_SECONDARY
                                    && k == ACTIVITY_CHECKPOINT_KEY
                        )
                })
                .map(|(idx, _)| idx)
                .unwrap();
            let row_idx = trace
                .iter()
                .enumerate()
                .find(|(idx, op)| {
                    *idx >= after
                        && matches!(
                            op,
                            TraceOp::Write(p, s, k)
                                if p == PRIMARY && s == ACTIVITY_SECONDARY && k == row_key
                        )
                })
                .map(|(idx, _)| idx)
                .unwrap();
            assert!(meta_idx < row_idx);
            row_idx
        }

        fn cc_entry(cc_id: ChannelId, claimed: i128) -> ActivityEntry {
            ActivityEntry {
                created_at_secs: 2,
                finalized: true,
                kind: ActivityKind::ChannelClose {
                    channel_id: cc_id,
                    claimed: SignedMsat(claimed),
                    closing_type: ClosingType::Cooperative {
                        channel_balance: Some(Msat(100_000)),
                    },
                    fee: Some(Msat(1_000)),
                    funding_txo: None,
                    status: CloseActivityStatus::Settled,
                    unlock_height: None,
                },
            }
        }

        #[test]
        fn sqlite_reused_keys_unpend_meta_before_row_and_survive_resume() {
            let dir = TempDataDir::new("activity-unpend-reuse");
            let cap = MaxActivityEntries::new(50).unwrap();
            let ls_hash = payment_hash(0x77);
            let cc_id = channel_id(0x88);
            let ls_failed = ActivityEntry {
                created_at_secs: 1,
                finalized: false,
                kind: ActivityKind::LnSend {
                    amount: Msat(10_000),
                    failure: Some(SendFailure::RouteNotFound),
                    fee: None,
                    payment_hash: Some(ls_hash),
                    payment_id: PaymentId(ls_hash.0),
                    status: LnSendActivityStatus::Failed,
                },
            };
            let ls_settled = ActivityEntry {
                created_at_secs: 1,
                finalized: true,
                kind: ActivityKind::LnSend {
                    amount: Msat(10_000),
                    failure: None,
                    fee: Some(Msat(250)),
                    payment_hash: Some(ls_hash),
                    payment_id: PaymentId(ls_hash.0),
                    status: LnSendActivityStatus::Settled,
                },
            };
            let cc_initial = cc_entry(cc_id, 90_000);
            let cc_late_sweep = cc_entry(cc_id, 95_000);

            block_on(async {
                let (kv, ..) = open_kv(&dir);
                init_schema(&kv, Network::Regtest, false).await.unwrap();
                let store = ActivityStore::new(kv);
                store.upsert_entry(ls_failed).await.unwrap();
                store.upsert_entry(cc_initial).await.unwrap();
                for seq in 3..=60_u64 {
                    store.upsert_entry(lr_entry(seq, 1_000)).await.unwrap();
                }
                store.run_index_scan().await.unwrap();
                set_opening_balance(&store, SignedMsat(100_000)).await;

                seed_legacy_phase1_meta(&store, cap, 500, 0).await;
                drop(store);

                let (kv, state, _, _) = open_kv(&dir);
                let store = ActivityStore::new(kv);
                store.upsert_entry(ls_settled.clone()).await.unwrap();
                store.upsert_entry(cc_late_sweep.clone()).await.unwrap();

                let trace = state.lock().unwrap().trace.clone();
                let after_ls =
                    assert_meta_written_before_row(&trace, &ls_settled.id().to_string(), 0);
                assert_meta_written_before_row(
                    &trace,
                    &cc_late_sweep.id().to_string(),
                    after_ls + 1,
                );

                assert_eq!(
                    store.resume_pending_delete(600).await.unwrap(),
                    ResumeOutcome::Deleted { count: 48 }
                );
                store.run_index_scan().await.unwrap();
                assert_eq!(
                    store.read_entry(ls_settled.id()).await.unwrap(),
                    Some(ls_settled)
                );
                assert_eq!(
                    store.read_entry(cc_late_sweep.id()).await.unwrap(),
                    Some(cc_late_sweep)
                );

                // Opening 100_000 + 58*1_000 - 10_250 (ls_settled) - 5_000 (cc_late_sweep)
                let expected_balance = Msat(142_750);
                let snap = store.index_snapshot().await;
                let meta = snap.meta.unwrap();
                assert_eq!(meta.checkpoint_count, 48);
                assert!(meta.pending_delete.is_empty());
                assert_eq!(snap.entry_count, 12);
                assert_eq!(
                    accounting_residual(
                        expected_balance,
                        &meta,
                        expect_known_sum(snap.total_entries_sum)
                    )
                    .unwrap(),
                    Some(SignedMsat::ZERO)
                );
            });
        }

        #[test]
        fn sqlite_in_memory_unpend_adds_full_delta_without_restart() {
            let dir = TempDataDir::new("activity-unpend-inmem");
            let cap = MaxActivityEntries::new(50).unwrap();
            let ls_hash = payment_hash(0x51);
            let ls_first = ActivityEntry {
                created_at_secs: 1,
                finalized: true,
                kind: ActivityKind::LnSend {
                    amount: Msat(2_000),
                    failure: None,
                    fee: Some(Msat(100)),
                    payment_hash: Some(ls_hash),
                    payment_id: PaymentId(ls_hash.0),
                    status: LnSendActivityStatus::Settled,
                },
            };
            let ls_updated = ActivityEntry {
                created_at_secs: 1,
                finalized: true,
                kind: ActivityKind::LnSend {
                    amount: Msat(2_000),
                    failure: None,
                    fee: Some(Msat(300)),
                    payment_hash: Some(ls_hash),
                    payment_id: PaymentId(ls_hash.0),
                    status: LnSendActivityStatus::Settled,
                },
            };

            block_on(async {
                let (kv, ..) = open_kv(&dir);
                init_schema(&kv, Network::Regtest, false).await.unwrap();
                let store = ActivityStore::new(kv);
                store.upsert_entry(ls_first).await.unwrap();
                for seq in 2..=60_u64 {
                    store.upsert_entry(lr_entry(seq, 1_000)).await.unwrap();
                }
                store.run_index_scan().await.unwrap();
                set_opening_balance(&store, SignedMsat(10_000)).await;

                seed_legacy_phase1_meta(&store, cap, 100, 0).await;

                assert!(matches!(
                    store.upsert_entry(ls_updated).await.unwrap(),
                    UpsertOutcome::Written
                ));
                let snap = store.index_snapshot().await;
                let meta = snap.meta.unwrap();
                assert_eq!(meta.checkpoint_count, 49);
                // Opening 10_000 + 59*1_000 - 2_300 = 66_700
                assert_eq!(
                    accounting_residual(
                        Msat(66_700),
                        &meta,
                        expect_known_sum(snap.total_entries_sum)
                    )
                    .unwrap(),
                    Some(SignedMsat::ZERO)
                );
            });
        }

        #[test]
        fn sqlite_background_scan_merges_live_upserts_and_retries_after_io_error() {
            let dir = TempDataDir::new("activity-scan-race");
            block_on(async {
                let (kv, ..) = open_kv(&dir);
                init_schema(&kv, Network::Regtest, false).await.unwrap();
                let seed_store = ActivityStore::new(kv);
                for seq in 1..=105_u64 {
                    seed_store.upsert_entry(lr_entry(seq, 1_000)).await.unwrap();
                }
                let meta = ActivityMeta {
                    opening_balance: Some(SignedMsat::ZERO),
                    checkpoint_balance: SignedMsat(1_000),
                    checkpoint_count: 1,
                    updated_at_secs: 10,
                    pending_delete: BTreeMap::from([(lr_entry(1, 1_000).id(), SignedMsat(1_000))]),
                };
                write_meta_raw(&seed_store.kv, &meta).await.unwrap();
                drop(seed_store);

                let (kv, state_race, entered_race, release_race) = open_kv(&dir);
                let store = ActivityStore::new(kv);
                state_race.lock().unwrap().pause_list_at = Some(2);

                let scan_task = store.spawn_index_scan(&Handle::current());
                entered_race.notified().await;

                // read_page serves directly from SQLite while scan is paused.
                let page = store.read_page(None, &Handle::current()).await.unwrap();
                assert_eq!(page.entries.len(), 50);
                assert!(page.next.is_some());
                assert!(page.checkpoint.is_none());

                // Live update to a key already in page 1 + brand-new key.
                let updated_105 = lr_entry(105, 5_000);
                let new_106 = lr_entry(106, 2_000);
                store.upsert_entry(updated_105).await.unwrap();
                store.upsert_entry(new_106.clone()).await.unwrap();

                release_race.notify_one();
                scan_task.await.unwrap().unwrap();

                let snap = store.index_snapshot().await;
                assert!(snap.index_ready);
                // 1..=105 minus pending_delete(1) + 106 = 105 entries
                assert_eq!(snap.entry_count, 105);
                assert_eq!(snap.order.last().copied(), Some(new_106.id()));
                assert!(!snap.order.contains(&lr_entry(1, 1_000).id()));
                // Total = 103*1_000 + 5_000 (105) + 2_000 (106) + 1_000 (checkpoint for 1) = 111_000
                assert_eq!(
                    accounting_residual(
                        Msat(111_000),
                        snap.meta.as_ref().unwrap(),
                        expect_known_sum(snap.total_entries_sum),
                    )
                    .unwrap(),
                    Some(SignedMsat::ZERO)
                );

                // Transient I/O failure leaves index_ready == false and allows clean retry.
                let (kv_retry, state_retry, _, _) = open_kv(&dir);
                let retry_store = ActivityStore::new(kv_retry);
                state_retry.lock().unwrap().fail_list_at = Some(2);
                assert!(matches!(
                    retry_store.run_index_scan().await,
                    Err(ActivityStoreError::Kv(_))
                ));
                assert!(!retry_store.index_snapshot().await.index_ready);
                assert_eq!(
                    retry_store
                        .run_checkpoint_step(MaxActivityEntries::new(50).unwrap(), 98)
                        .await
                        .unwrap(),
                    CheckpointStepOutcome::ResumedDelete { deleted: 1 }
                );
                assert_eq!(
                    retry_store
                        .run_checkpoint_step(MaxActivityEntries::new(50).unwrap(), 99)
                        .await
                        .unwrap(),
                    CheckpointStepOutcome::SuspendedScanPending
                );
                retry_store
                    .upsert_entry(lr_entry(107, 3_000))
                    .await
                    .unwrap();
                state_retry.lock().unwrap().fail_list_at = None;
                retry_store.run_index_scan().await.unwrap();
                let snap_retry = retry_store.index_snapshot().await;
                assert!(snap_retry.index_ready);
                assert_eq!(snap_retry.entry_count, 106);
                assert_eq!(
                    accounting_residual(
                        Msat(114_000),
                        snap_retry.meta.as_ref().unwrap(),
                        expect_known_sum(snap_retry.total_entries_sum),
                    )
                    .unwrap(),
                    Some(SignedMsat::ZERO)
                );
            });
        }

        #[test]
        fn sqlite_corrupt_rows_surface_per_entry_and_are_never_overwritten() {
            let dir = TempDataDir::new("activity-corrupt-rows");
            block_on(async {
                let (kv, state, _, _) = open_kv(&dir);
                init_schema(&kv, Network::Regtest, false).await.unwrap();
                let store = ActivityStore::new(kv.clone());

                let (good1, good2, corrupt_entry, unreadable_entry) = (
                    lr_entry(1, 1_000),
                    lr_entry(4, 4_000),
                    lr_entry(2, 2_000),
                    lr_entry(3, 3_000),
                );
                let (corrupt_key, unreadable_key) = (
                    corrupt_entry.id().to_string(),
                    unreadable_entry.id().to_string(),
                );
                let corrupt_bytes = vec![9, 9, 9];
                let invalid_key = "bad_key_name".to_string();

                store.upsert_entry(good1.clone()).await.unwrap();
                kv.write(
                    PRIMARY,
                    ACTIVITY_SECONDARY,
                    &corrupt_key,
                    corrupt_bytes.clone(),
                )
                .await
                .unwrap();
                kv.write(PRIMARY, ACTIVITY_SECONDARY, &invalid_key, vec![1])
                    .await
                    .unwrap();
                store.upsert_entry(unreadable_entry.clone()).await.unwrap();
                store.upsert_entry(good2.clone()).await.unwrap();
                set_opening_balance(&store, SignedMsat::ZERO).await;

                state.lock().unwrap().fail_read_invalid_data = Some((
                    PRIMARY.into(),
                    ACTIVITY_SECONDARY.into(),
                    unreadable_key.clone(),
                ));

                let page = store.read_page(None, &Handle::current()).await.unwrap();
                assert!(page.next.is_none());
                assert_eq!(
                    page.checkpoint.unwrap().opening_balance,
                    Some(SignedMsat::ZERO)
                );
                assert_eq!(page.entries.len(), 5);
                assert!(matches!(&page.entries[0], ActivityPageEntry::Entry(e) if *e == good2));
                assert!(matches!(
                    &page.entries[1],
                    ActivityPageEntry::Problem { error: ActivityEntryError::UnreadableValue { id, .. }, id: Some(opt_id), key }
                        if *id == unreadable_entry.id() && *opt_id == *id && *key == unreadable_key
                ));
                assert!(matches!(
                    &page.entries[2],
                    ActivityPageEntry::Problem { error: ActivityEntryError::InvalidKey { key, .. }, id: None, .. }
                        if *key == invalid_key
                ));
                assert!(matches!(
                    &page.entries[3],
                    ActivityPageEntry::Problem { error: ActivityEntryError::CorruptRecord { id, key, .. }, id: Some(opt_id), .. }
                        if *id == corrupt_entry.id() && *opt_id == *id && *key == corrupt_key
                ));
                assert!(matches!(&page.entries[4], ActivityPageEntry::Entry(e) if *e == good1));

                store.run_index_scan().await.unwrap();
                assert!(store.index_snapshot().await.corrupt_rows_present);
                assert!(matches!(
                    store.read_entry(corrupt_entry.id()).await,
                    Err(ActivityStoreError::CorruptEntry { id, source })
                        if id == corrupt_entry.id()
                            && matches!(
                                *source,
                                CorruptRowError::Decode(ActivityDecodeError::UnsupportedVersion { found: 9, known: 2 })
                            )
                ));
                assert!(matches!(
                    store.upsert_entry(corrupt_entry.clone()).await.unwrap(),
                    UpsertOutcome::PassedOverCorrupt {
                        id,
                        source: CorruptRowError::Decode(ActivityDecodeError::UnsupportedVersion { found: 9, known: 2 }),
                    } if id == corrupt_entry.id()
                ));
                assert_eq!(
                    kv.read_optional(PRIMARY, ACTIVITY_SECONDARY, &corrupt_key)
                        .await
                        .unwrap(),
                    Some(corrupt_bytes)
                );

                state.lock().unwrap().fail_read_invalid_data = None;
                state.lock().unwrap().fail_read_io = Some((
                    PRIMARY.into(),
                    ACTIVITY_SECONDARY.into(),
                    good1.id().to_string(),
                ));
                assert!(matches!(
                    store.read_page(None, &Handle::current()).await,
                    Err(ActivityPageError::Kv { next: None, .. })
                ));
            });
        }

        #[test]
        fn sqlite_never_prunes_pending_entries_or_refuses_writes() {
            let dir = TempDataDir::new("activity-pending-no-prune");
            let cap = MaxActivityEntries::new(50).unwrap();
            block_on(async {
                let (kv, _, _, _) = open_kv(&dir);
                init_schema(&kv, Network::Regtest, false).await.unwrap();
                let store = ActivityStore::new(kv);
                for seq in 1..=60_u64 {
                    let mut raw = [0_u8; 32];
                    raw[..8].copy_from_slice(&seq.to_be_bytes());
                    let entry = ActivityEntry {
                        created_at_secs: seq,
                        finalized: false,
                        kind: ActivityKind::LnSend {
                            amount: Msat(1_000),
                            failure: None,
                            fee: None,
                            payment_hash: Some(PaymentHash(raw)),
                            payment_id: PaymentId(raw),
                            status: LnSendActivityStatus::Pending,
                        },
                    };
                    assert!(matches!(
                        store.upsert_entry(entry).await.unwrap(),
                        UpsertOutcome::Written
                    ));
                }
                store.run_index_scan().await.unwrap();
                assert_eq!(
                    store.run_checkpoint_step(cap, 100).await.unwrap(),
                    CheckpointStepOutcome::NoOp
                );
                assert_eq!(store.index_snapshot().await.entry_count, 60);
                assert!(matches!(
                    store.upsert_entry(lr_entry(999, 5_000)).await.unwrap(),
                    UpsertOutcome::Written
                ));
                assert_eq!(store.index_snapshot().await.entry_count, 61);
            });
        }

        #[test]
        fn sqlite_phase1_commit_then_error_invalidates_and_preserves_reused_key() {
            let dir = TempDataDir::new("activity-p1-ambiguous");
            let cap = MaxActivityEntries::new(50).unwrap();
            let ls_hash = payment_hash(0x61);
            let ls_failed = ActivityEntry {
                created_at_secs: 1,
                finalized: false,
                kind: ActivityKind::LnSend {
                    amount: Msat(5_000),
                    failure: Some(SendFailure::RouteNotFound),
                    fee: None,
                    payment_hash: Some(ls_hash),
                    payment_id: PaymentId(ls_hash.0),
                    status: LnSendActivityStatus::Failed,
                },
            };
            let ls_settled = ActivityEntry {
                created_at_secs: 1,
                finalized: true,
                kind: ActivityKind::LnSend {
                    amount: Msat(5_000),
                    failure: None,
                    fee: Some(Msat(100)),
                    payment_hash: Some(ls_hash),
                    payment_id: PaymentId(ls_hash.0),
                    status: LnSendActivityStatus::Settled,
                },
            };

            block_on(async {
                let (kv, state, ..) = open_kv(&dir);
                init_schema(&kv, Network::Regtest, false).await.unwrap();
                let store = ActivityStore::new(kv);
                store.upsert_entry(ls_failed).await.unwrap();
                for seq in 2..=60_u64 {
                    store.upsert_entry(lr_entry(seq, 1_000)).await.unwrap();
                }
                store.run_index_scan().await.unwrap();
                set_opening_balance(&store, SignedMsat(10_000)).await;

                state.lock().unwrap().fail_write_after_commit_key = Some((
                    PRIMARY.into(),
                    ACTIVITY_META_SECONDARY.into(),
                    ACTIVITY_CHECKPOINT_KEY.into(),
                ));
                assert!(matches!(
                    store.run_checkpoint_step(cap, 100).await,
                    Err(ActivityStoreError::Kv(_))
                ));
                let snap = store.index_snapshot().await;
                assert!(!snap.index_ready);
                assert!(snap.meta.is_none());

                store.upsert_entry(ls_settled.clone()).await.unwrap();
                drop(store);

                let (kv, ..) = open_kv(&dir);
                let store = ActivityStore::new(kv);
                assert_eq!(
                    store.resume_pending_delete(200).await.unwrap(),
                    ResumeOutcome::Idle
                );
                store.run_index_scan().await.unwrap();
                assert_eq!(
                    store.read_entry(ls_settled.id()).await.unwrap(),
                    Some(ls_settled)
                );
                // Opening 10_000 + 59*1_000 - 5_100 = 63_900
                let snap = store.index_snapshot().await;
                assert_eq!(
                    accounting_residual(
                        Msat(63_900),
                        snap.meta.as_ref().unwrap(),
                        expect_known_sum(snap.total_entries_sum),
                    )
                    .unwrap(),
                    Some(SignedMsat::ZERO)
                );
            });
        }

        #[test]
        fn sqlite_reused_key_already_deleted_by_phase2_keeps_folded_delta() {
            let dir = TempDataDir::new("activity-reuse-after-p2-del");
            let cap = MaxActivityEntries::new(50).unwrap();
            let cc_id = channel_id(0x41);
            let cc_initial = cc_entry(cc_id, 90_000);
            let cc_late_sweep = cc_entry(cc_id, 95_000);

            block_on(async {
                let (kv, ..) = open_kv(&dir);
                init_schema(&kv, Network::Regtest, false).await.unwrap();
                let store = ActivityStore::new(kv);
                store.upsert_entry(cc_initial).await.unwrap();
                for seq in 2..=60_u64 {
                    store.upsert_entry(lr_entry(seq, 1_000)).await.unwrap();
                }
                store.run_index_scan().await.unwrap();
                set_opening_balance(&store, SignedMsat(100_000)).await;

                seed_legacy_phase1_meta(&store, cap, 100, 10).await;
                // Find a key legacy Phase 2 already removed from SQLite before crashing.
                let removed_id = {
                    let meta = store.read_meta().await.unwrap();
                    let mut found = None;
                    for id in meta.pending_delete.keys() {
                        if store.read_entry(*id).await.unwrap().is_none() {
                            found = Some(*id);
                            break;
                        }
                    }
                    found.unwrap()
                };
                let pre_meta = store.read_meta().await.unwrap();
                assert_eq!(pre_meta.checkpoint_count, 50);
                drop(store);

                let (kv, ..) = open_kv(&dir);
                let store = ActivityStore::new(kv);
                let reused = match removed_id {
                    ActivityId::LnReceive(pid) => ActivityEntry {
                        created_at_secs: 500,
                        finalized: true,
                        kind: ActivityKind::LnReceive {
                            amount: Msat(2_500),
                            fee: Msat(0),
                            payment_hash: PaymentHash(pid.0),
                            payment_id: pid,
                        },
                    },
                    ActivityId::ChannelClose(id) if id == cc_id => cc_late_sweep.clone(),
                    other => panic!("unexpected removed key {other}"),
                };
                let reused_delta = match reused.net_delta().unwrap() {
                    Priced::Known(d) => d.0,
                    Priced::Unknown => panic!("expected known delta"),
                };
                store.upsert_entry(reused.clone()).await.unwrap();

                let after_meta = store.read_meta().await.unwrap();
                assert_eq!(after_meta.checkpoint_balance, pre_meta.checkpoint_balance);
                assert_eq!(after_meta.checkpoint_count, pre_meta.checkpoint_count);
                assert!(!after_meta.pending_delete.contains_key(&removed_id));

                assert_eq!(
                    store.resume_pending_delete(200).await.unwrap(),
                    ResumeOutcome::Deleted { count: 49 }
                );
                store.run_index_scan().await.unwrap();
                assert_eq!(store.read_entry(removed_id).await.unwrap(), Some(reused));

                // Opening 100_000 - 10_000 (cc_initial) + 59*1_000 + reused_delta
                let expected = Msat(u64::try_from(149_000_i128 + reused_delta).unwrap());
                let snap = store.index_snapshot().await;
                assert_eq!(
                    accounting_residual(
                        expected,
                        snap.meta.as_ref().unwrap(),
                        expect_known_sum(snap.total_entries_sum),
                    )
                    .unwrap(),
                    Some(SignedMsat::ZERO)
                );
            });
        }

        #[test]
        fn sqlite_unpend_then_row_write_failure_stays_consistent() {
            for already_deleted in [0_usize, 10_usize] {
                let dir = TempDataDir::new(&format!("activity-unpend-fail-{already_deleted}"));
                let cap = MaxActivityEntries::new(50).unwrap();
                block_on(async {
                    let (kv, state, ..) = open_kv(&dir);
                    init_schema(&kv, Network::Regtest, false).await.unwrap();
                    let store = ActivityStore::new(kv);
                    for seq in 1..=60_u64 {
                        store.upsert_entry(lr_entry(seq, 1_000)).await.unwrap();
                    }
                    store.run_index_scan().await.unwrap();
                    set_opening_balance(&store, SignedMsat::ZERO).await;

                    seed_legacy_phase1_meta(&store, cap, 100, already_deleted).await;

                    let meta_before = store.read_meta().await.unwrap();
                    let mut target = None;
                    for id in meta_before.pending_delete.keys() {
                        let exists = store.read_entry(*id).await.unwrap().is_some();
                        if (already_deleted == 0 && exists) || (already_deleted == 10 && !exists) {
                            target = Some(*id);
                            break;
                        }
                    }
                    let target_id = target.unwrap();
                    let ActivityId::LnReceive(pid) = target_id else {
                        panic!("expected lr id");
                    };
                    let replacement = ActivityEntry {
                        created_at_secs: 999,
                        finalized: true,
                        kind: ActivityKind::LnReceive {
                            amount: Msat(7_000),
                            fee: Msat(0),
                            payment_hash: PaymentHash(pid.0),
                            payment_id: pid,
                        },
                    };
                    state.lock().unwrap().fail_write_key = Some((
                        PRIMARY.into(),
                        ACTIVITY_SECONDARY.into(),
                        target_id.to_string(),
                    ));
                    assert!(matches!(
                        store.upsert_entry(replacement).await,
                        Err(ActivityStoreError::Kv(_))
                    ));
                    let expected = Msat(60_000);
                    let snap = store.index_snapshot().await;
                    assert!(!snap.index_ready);
                    assert_eq!(snap.total_entries_sum, EntriesSum::PendingScan);
                    store.run_index_scan().await.unwrap();
                    let snap = store.index_snapshot().await;
                    assert_eq!(
                        accounting_residual(
                            expected,
                            snap.meta.as_ref().unwrap(),
                            expect_known_sum(snap.total_entries_sum),
                        )
                        .unwrap(),
                        Some(SignedMsat::ZERO)
                    );
                    drop(store);

                    let (kv, ..) = open_kv(&dir);
                    let store = ActivityStore::new(kv);
                    store.resume_pending_delete(200).await.unwrap();
                    store.run_index_scan().await.unwrap();
                    let snap = store.index_snapshot().await;
                    assert_eq!(
                        accounting_residual(
                            expected,
                            snap.meta.as_ref().unwrap(),
                            expect_known_sum(snap.total_entries_sum),
                        )
                        .unwrap(),
                        Some(SignedMsat::ZERO)
                    );
                });
            }
        }

        #[test]
        fn sqlite_corrupt_checkpoint_meta_passes_over_on_upsert_and_refuses_checkpoint() {
            let dir = TempDataDir::new("activity-corrupt-meta");
            block_on(async {
                let (kv, ..) = open_kv(&dir);
                init_schema(&kv, Network::Regtest, false).await.unwrap();
                let store = ActivityStore::new(kv.clone());
                let bad_bytes = vec![0x09, 0x00, 0x01];
                kv.write(
                    PRIMARY,
                    ACTIVITY_META_SECONDARY,
                    ACTIVITY_CHECKPOINT_KEY,
                    bad_bytes.clone(),
                )
                .await
                .unwrap();

                assert!(matches!(
                    store.read_meta().await,
                    Err(ActivityStoreError::CorruptMeta(err))
                        if matches!(*err, CorruptMetaError::Decode(ActivityDecodeError::UnsupportedVersion { found: 9, known: 1 }))
                ));
                assert!(matches!(
                    store.read_page(None, &Handle::current()).await,
                    Err(ActivityPageError::CorruptMeta { next: None, source })
                        if matches!(*source, CorruptMetaError::Decode(_))
                ));
                assert!(matches!(
                    store.resume_pending_delete(10).await,
                    Err(ActivityStoreError::CorruptMeta(_))
                ));
                assert!(matches!(
                    store
                        .run_checkpoint_step(MaxActivityEntries::new(50).unwrap(), 10)
                        .await,
                    Err(ActivityStoreError::CorruptMeta(_))
                ));
                // Row writes still succeed while leaving corrupt checkpoint bytes untouched.
                assert!(matches!(
                    store.upsert_entry(lr_entry(1, 1_000)).await.unwrap(),
                    UpsertOutcome::Written
                ));
                let snap = store.index_snapshot().await;
                assert!(snap.corrupt_meta);
                assert!(snap.corrupt_rows_present);
                assert_eq!(
                    kv.read_optional(PRIMARY, ACTIVITY_META_SECONDARY, ACTIVITY_CHECKPOINT_KEY)
                        .await
                        .unwrap(),
                    Some(bad_bytes)
                );

                // InvalidData on checkpoint read is also classified as CorruptMeta.
                let (kv_inv, state_inv, ..) = open_kv(&dir);
                let store_inv = ActivityStore::new(kv_inv);
                state_inv.lock().unwrap().fail_read_invalid_data = Some((
                    PRIMARY.into(),
                    ACTIVITY_META_SECONDARY.into(),
                    ACTIVITY_CHECKPOINT_KEY.into(),
                ));
                assert!(matches!(
                    store_inv.read_meta().await,
                    Err(ActivityStoreError::CorruptMeta(err))
                        if matches!(*err, CorruptMetaError::UnreadableValue(_))
                ));
                assert!(matches!(
                    store_inv.read_page(None, &Handle::current()).await,
                    Err(ActivityPageError::CorruptMeta { next: None, source })
                        if matches!(*source, CorruptMetaError::UnreadableValue(_))
                ));
            });
        }

        #[test]
        fn sqlite_scan_treats_overflowing_net_delta_as_corrupt() {
            let dir = TempDataDir::new("activity-scan-overflow");
            block_on(async {
                let (kv, ..) = open_kv(&dir);
                init_schema(&kv, Network::Regtest, false).await.unwrap();
                let store = ActivityStore::new(kv.clone());
                let overflowing = ActivityEntry {
                    created_at_secs: 1,
                    finalized: true,
                    kind: ActivityKind::ChannelClose {
                        channel_id: channel_id(0xaa),
                        claimed: SignedMsat(i128::MIN),
                        closing_type: ClosingType::Cooperative {
                            channel_balance: Some(Msat(1)),
                        },
                        fee: Some(Msat(0)),
                        funding_txo: None,
                        status: CloseActivityStatus::Settled,
                        unlock_height: None,
                    },
                };
                kv.write(
                    PRIMARY,
                    ACTIVITY_SECONDARY,
                    &overflowing.id().to_string(),
                    encode_activity_entry(&overflowing),
                )
                .await
                .unwrap();
                store.upsert_entry(lr_entry(2, 1_000)).await.unwrap();

                store.run_index_scan().await.unwrap();
                let snap = store.index_snapshot().await;
                assert!(snap.index_ready);
                assert!(snap.corrupt_rows_present);
                assert_eq!(snap.entry_count, 1);
            });
        }

        #[test]
        fn sqlite_row_write_commit_then_error_in_ready_invalidates_and_rescans() {
            let dir = TempDataDir::new("activity-row-ambiguous-ready");
            block_on(async {
                let (kv, state, ..) = open_kv(&dir);
                init_schema(&kv, Network::Regtest, false).await.unwrap();
                let store = ActivityStore::new(kv);
                store.upsert_entry(lr_entry(1, 1_000)).await.unwrap();
                store.run_index_scan().await.unwrap();
                set_opening_balance(&store, SignedMsat::ZERO).await;

                let updated = lr_entry(1, 5_000);
                state.lock().unwrap().fail_write_after_commit_key = Some((
                    PRIMARY.into(),
                    ACTIVITY_SECONDARY.into(),
                    updated.id().to_string(),
                ));
                assert!(matches!(
                    store.upsert_entry(updated.clone()).await,
                    Err(ActivityStoreError::Kv(_))
                ));
                let snap = store.index_snapshot().await;
                assert!(!snap.index_ready);
                assert_eq!(snap.total_entries_sum, EntriesSum::PendingScan);

                store.run_index_scan().await.unwrap();
                let snap = store.index_snapshot().await;
                assert!(snap.index_ready);
                assert_eq!(store.read_entry(updated.id()).await.unwrap(), Some(updated));
                assert_eq!(
                    accounting_residual(
                        Msat(5_000),
                        snap.meta.as_ref().unwrap(),
                        expect_known_sum(snap.total_entries_sum),
                    )
                    .unwrap(),
                    Some(SignedMsat::ZERO)
                );
            });
        }

        #[test]
        fn sqlite_row_write_commit_then_error_in_building_restarts_stale_scan() {
            let dir = TempDataDir::new("activity-row-ambiguous-building");
            block_on(async {
                let (kv, ..) = open_kv(&dir);
                init_schema(&kv, Network::Regtest, false).await.unwrap();
                let seed = ActivityStore::new(kv);
                for seq in 1..=60_u64 {
                    seed.upsert_entry(lr_entry(seq, 1_000)).await.unwrap();
                }
                set_opening_balance(&seed, SignedMsat::ZERO).await;
                drop(seed);

                let (kv, state, entered, release) = open_kv(&dir);
                let store = ActivityStore::new(kv);
                state.lock().unwrap().pause_list_at = Some(2);

                let scan_task = store.spawn_index_scan(&Handle::current());
                entered.notified().await;

                // Modify a key already scanned on page 1 (newest-first: key 60).
                let updated = lr_entry(60, 9_000);
                state.lock().unwrap().fail_write_after_commit_key = Some((
                    PRIMARY.into(),
                    ACTIVITY_SECONDARY.into(),
                    updated.id().to_string(),
                ));
                assert!(matches!(
                    store.upsert_entry(updated.clone()).await,
                    Err(ActivityStoreError::Kv(_))
                ));

                release.notify_one();
                scan_task.await.unwrap().unwrap();

                let snap = store.index_snapshot().await;
                assert!(snap.index_ready);
                assert_eq!(snap.entry_count, 60);
                // 59*1_000 + 9_000 = 68_000
                assert_eq!(
                    accounting_residual(
                        Msat(68_000),
                        snap.meta.as_ref().unwrap(),
                        expect_known_sum(snap.total_entries_sum),
                    )
                    .unwrap(),
                    Some(SignedMsat::ZERO)
                );
            });
        }

        #[test]
        fn sqlite_corrupt_checkpoint_meta_fresh_store_modify_entry() {
            let dir = TempDataDir::new("activity-corrupt-meta-fresh");
            let bad_bytes = vec![0x09, 0x00, 0x01];
            block_on(async {
                let (kv, ..) = open_kv(&dir);
                init_schema(&kv, Network::Regtest, false).await.unwrap();
                kv.write(
                    PRIMARY,
                    ACTIVITY_META_SECONDARY,
                    ACTIVITY_CHECKPOINT_KEY,
                    bad_bytes.clone(),
                )
                .await
                .unwrap();
                drop(kv);

                // Fresh store sees corrupt raw bytes on first modify_entry.
                let (kv, ..) = open_kv(&dir);
                let store = ActivityStore::new(kv.clone());
                assert!(matches!(
                    store.upsert_entry(lr_entry(1, 1_000)).await.unwrap(),
                    UpsertOutcome::Written
                ));
                let snap = store.index_snapshot().await;
                assert!(snap.corrupt_meta);
                assert!(snap.corrupt_rows_present);
                assert_eq!(
                    kv.read_optional(PRIMARY, ACTIVITY_META_SECONDARY, ACTIVITY_CHECKPOINT_KEY)
                        .await
                        .unwrap(),
                    Some(bad_bytes)
                );
                drop(store);

                // Fresh store sees InvalidData on first modify_entry.
                let (kv, state, ..) = open_kv(&dir);
                state.lock().unwrap().fail_read_invalid_data = Some((
                    PRIMARY.into(),
                    ACTIVITY_META_SECONDARY.into(),
                    ACTIVITY_CHECKPOINT_KEY.into(),
                ));
                let store = ActivityStore::new(kv);
                assert!(matches!(
                    store.upsert_entry(lr_entry(2, 2_000)).await.unwrap(),
                    UpsertOutcome::Written
                ));
                let snap = store.index_snapshot().await;
                assert!(snap.corrupt_meta);
                assert!(snap.corrupt_rows_present);
                assert_eq!(
                    store.read_entry(lr_entry(2, 2_000).id()).await.unwrap(),
                    Some(lr_entry(2, 2_000))
                );
            });
        }

        #[test]
        #[expect(
            clippy::too_many_lines,
            reason = "exercises all modify_entry_with_extra_ops pre-commit, defect, empty-op, write-fail, and post-commit index rules"
        )]
        fn modify_entry_with_extra_ops_covers_pre_commit_defects_empty_ops_and_post_commit_index_error()
         {
            let dir = TempDataDir::new("activity-modify-extra-ops");
            block_on(async {
                let (kv, state, ..) = open_kv(&dir);
                init_schema(&kv, Network::Regtest, false).await.unwrap();
                let store = ActivityStore::new(kv.clone());
                store.run_index_scan().await.unwrap();

                let extra = |tag: &str, val: &[u8]| {
                    vec![put_op(
                        crate::kv::SENDS_SECONDARY,
                        format!("extra_{tag}"),
                        val.to_vec(),
                    )]
                };
                let read_extra = |kv: &KvStore, tag: &str| {
                    let kv = kv.clone();
                    let key = format!("extra_{tag}");
                    async move {
                        kv.read_optional(PRIMARY, crate::kv::SENDS_SECONDARY, &key)
                            .await
                            .unwrap()
                    }
                };

                // 1. Unchanged (`f` returns None and `f` returns identical entry) still commits extra_ops.
                let entry1 = lr_entry(1, 1_000);
                store.upsert_entry(entry1.clone()).await.unwrap();
                assert!(matches!(
                    store
                        .modify_entry_with_extra_ops(
                            entry1.id(),
                            extra("none", b"v1"),
                            PreCommitActivityFailure::AbortBatch,
                            |_| None,
                        )
                        .await
                        .unwrap(),
                    ModifyOutcome::Unchanged
                ));
                assert_eq!(read_extra(&kv, "none").await, Some(b"v1".to_vec()));

                assert!(matches!(
                    store
                        .modify_entry_with_extra_ops(
                            entry1.id(),
                            extra("same", b"v2"),
                            PreCommitActivityFailure::AbortBatch,
                            |existing| existing,
                        )
                        .await
                        .unwrap(),
                    ModifyOutcome::Unchanged
                ));
                assert_eq!(read_extra(&kv, "same").await, Some(b"v2".to_vec()));

                // 2. Corrupt existing row marks corrupt and commits extra_ops alone.
                let corrupt_id = lr_entry(2, 1_000).id();
                kv.write(
                    PRIMARY,
                    ACTIVITY_SECONDARY,
                    &corrupt_id.to_string(),
                    vec![0xff],
                )
                .await
                .unwrap();
                assert!(matches!(
                    store
                        .modify_entry_with_extra_ops(
                            corrupt_id,
                            extra("corrupt", b"v3"),
                            PreCommitActivityFailure::AbortBatch,
                            |_| Some(lr_entry(2, 2_000)),
                        )
                        .await
                        .unwrap(),
                    ModifyOutcome::PassedOverCorrupt { id, .. } if id == corrupt_id
                ));
                assert_eq!(read_extra(&kv, "corrupt").await, Some(b"v3".to_vec()));
                assert!(store.index_snapshot().await.corrupt_rows_present);

                // 3. InvalidEntry (wrong id) and Arithmetic (overflowing net_delta) commit extra_ops alone.
                let invalid_id = lr_entry(3, 1_000).id();
                assert!(matches!(
                    store
                        .modify_entry_with_extra_ops(
                            invalid_id,
                            extra("invalid", b"v4"),
                            PreCommitActivityFailure::AbortBatch,
                            |_| Some(lr_entry(99, 1_000)),
                        )
                        .await
                        .unwrap(),
                    ModifyOutcome::Unchanged
                ));
                assert_eq!(read_extra(&kv, "invalid").await, Some(b"v4".to_vec()));

                let arith_id = ActivityId::ChannelClose(channel_id(0x33));
                let overflowing_cc = ActivityEntry {
                    created_at_secs: 3,
                    finalized: true,
                    kind: ActivityKind::ChannelClose {
                        channel_id: channel_id(0x33),
                        claimed: SignedMsat(i128::MIN),
                        closing_type: ClosingType::Cooperative {
                            channel_balance: Some(Msat(1)),
                        },
                        fee: Some(Msat(1)),
                        funding_txo: None,
                        status: CloseActivityStatus::Settled,
                        unlock_height: None,
                    },
                };
                assert!(matches!(
                    store
                        .modify_entry_with_extra_ops(
                            arith_id,
                            extra("arith", b"v5"),
                            PreCommitActivityFailure::AbortBatch,
                            |_| Some(overflowing_cc),
                        )
                        .await
                        .unwrap(),
                    ModifyOutcome::Unchanged
                ));
                assert_eq!(read_extra(&kv, "arith").await, Some(b"v5".to_vec()));

                // 4. Pre-commit transient KV read error: AbortBatch vs CommitExtraOpsOnly (empty & non-empty).
                let read_fail_id = lr_entry(4, 1_000).id();
                state.lock().unwrap().fail_read_io = Some((
                    PRIMARY.into(),
                    ACTIVITY_SECONDARY.into(),
                    read_fail_id.to_string(),
                ));
                assert!(matches!(
                    store
                        .modify_entry_with_extra_ops(
                            read_fail_id,
                            extra("abort_nonempty", b"v6"),
                            PreCommitActivityFailure::AbortBatch,
                            |_| Some(lr_entry(4, 1_000)),
                        )
                        .await,
                    Err(ModifyBatchError::Activity(ActivityStoreError::Kv(_)))
                ));
                assert_eq!(read_extra(&kv, "abort_nonempty").await, None);

                assert!(matches!(
                    store
                        .modify_entry_with_extra_ops(
                            read_fail_id,
                            Vec::new(),
                            PreCommitActivityFailure::AbortBatch,
                            |_| Some(lr_entry(4, 1_000)),
                        )
                        .await,
                    Err(ModifyBatchError::Activity(ActivityStoreError::Kv(_)))
                ));

                assert!(matches!(
                    store
                        .modify_entry_with_extra_ops(
                            read_fail_id,
                            extra("commit_only", b"v7"),
                            PreCommitActivityFailure::CommitExtraOpsOnly,
                            |_| Some(lr_entry(4, 1_000)),
                        )
                        .await
                        .unwrap(),
                    ModifyOutcome::Unchanged
                ));
                assert_eq!(read_extra(&kv, "commit_only").await, Some(b"v7".to_vec()));

                assert!(matches!(
                    store
                        .modify_entry_with_extra_ops(
                            read_fail_id,
                            Vec::new(),
                            PreCommitActivityFailure::CommitExtraOpsOnly,
                            |_| Some(lr_entry(4, 1_000)),
                        )
                        .await
                        .unwrap(),
                    ModifyOutcome::Unchanged
                ));
                state.lock().unwrap().fail_read_io = None;

                // 5. Failed write_batch always surfaces as BatchWrite error (even under CommitExtraOpsOnly).
                let write_fail_id = lr_entry(5, 1_000).id();
                state.lock().unwrap().fail_write_key = Some((
                    PRIMARY.into(),
                    ACTIVITY_SECONDARY.into(),
                    write_fail_id.to_string(),
                ));
                assert!(matches!(
                    store
                        .modify_entry_with_extra_ops(
                            write_fail_id,
                            extra("write_fail", b"v8"),
                            PreCommitActivityFailure::CommitExtraOpsOnly,
                            |_| Some(lr_entry(5, 1_000)),
                        )
                        .await,
                    Err(ModifyBatchError::BatchWrite(KvError::Io { .. }))
                ));
                assert_eq!(read_extra(&kv, "write_fail").await, None);
                assert!(!store.index_snapshot().await.index_ready);
                state.lock().unwrap().fail_write_key = None;

                // 6. Post-commit index arithmetic error invalidates index without failing committed money write.
                store.run_index_scan().await.unwrap();
                {
                    let mut guard = store.writer.lock().await;
                    let ScanState::Ready(ref mut index) = guard.scan else {
                        panic!("expected ready index");
                    };
                    index.settled_sum = SignedMsat(i128::MAX);
                }
                let post_commit_id = lr_entry(6, 1_000).id();
                assert!(matches!(
                    store
                        .modify_entry_with_extra_ops(
                            post_commit_id,
                            extra("post_commit", b"v9"),
                            PreCommitActivityFailure::AbortBatch,
                            |_| Some(lr_entry(6, 1_000)),
                        )
                        .await
                        .unwrap(),
                    ModifyOutcome::Written
                ));
                assert_eq!(read_extra(&kv, "post_commit").await, Some(b"v9".to_vec()));
                assert_eq!(
                    store.read_entry(post_commit_id).await.unwrap(),
                    Some(lr_entry(6, 1_000))
                );
                assert!(!store.index_snapshot().await.index_ready);
            });
        }

        #[test]
        #[expect(
            clippy::too_many_lines,
            reason = "tests atomic cc_+close_txs_ prune and >500-entry legacy ResumeDelete chunking"
        )]
        fn sqlite_prune_removes_close_txs_atomically_and_chunks_large_legacy_resume() {
            struct RecordingBatchStore {
                batches: Arc<StdMutex<Vec<Vec<BatchOp>>>>,
                inner: SqliteStore,
            }
            impl KVStore for RecordingBatchStore {
                fn read(
                    &self,
                    p: &str,
                    s: &str,
                    k: &str,
                ) -> impl Future<Output = Result<Vec<u8>, io::Error>> + 'static + Send
                {
                    self.inner.read(p, s, k)
                }
                fn write(
                    &self,
                    p: &str,
                    s: &str,
                    k: &str,
                    buf: Vec<u8>,
                ) -> impl Future<Output = Result<(), io::Error>> + 'static + Send {
                    self.inner.write(p, s, k, buf)
                }
                fn remove(
                    &self,
                    p: &str,
                    s: &str,
                    k: &str,
                    lazy: bool,
                ) -> impl Future<Output = Result<(), io::Error>> + 'static + Send {
                    self.inner.remove(p, s, k, lazy)
                }
                fn list(
                    &self,
                    p: &str,
                    s: &str,
                ) -> impl Future<Output = Result<Vec<String>, io::Error>> + 'static + Send
                {
                    self.inner.list(p, s)
                }
            }
            impl PaginatedKVStore for RecordingBatchStore {
                fn list_paginated(
                    &self,
                    p: &str,
                    s: &str,
                    tok: Option<PageToken>,
                ) -> impl Future<Output = Result<PaginatedListResponse, io::Error>> + 'static + Send
                {
                    self.inner.list_paginated(p, s, tok)
                }
            }
            impl tender_ldk_engine::io::BatchKVStore for RecordingBatchStore {
                fn write_batch(
                    &self,
                    ops: Vec<BatchOp>,
                ) -> impl Future<Output = io::Result<()>> + 'static + Send {
                    self.batches.lock().unwrap().push(ops.clone());
                    self.inner.write_batch(ops)
                }
            }

            // Part A: pruning cc_<chan> removes close_txs_<chan> in the same atomic batch,
            // and rolling back leaves both untouched.
            let dir_a = TempDataDir::new("activity-prune-close-txs");
            let cap = MaxActivityEntries::new(50).unwrap();
            let cc_id = channel_id(0xa1);
            let close_meta_key = close_txs_key(cc_id);
            let close_txs = ChannelCloseTxs {
                close_txid: Some(Txid::from_byte_array([0x71; 32])),
                settled_at_height: Some(100),
                txs: BTreeMap::new(),
            };
            block_on(async {
                let (kv, state, ..) = open_kv(&dir_a);
                init_schema(&kv, Network::Regtest, false).await.unwrap();
                let store = ActivityStore::new(kv.clone());
                store
                    .update_channel_close(cc_id, |_, _, _| {
                        Some((cc_entry(cc_id, 90_000), close_txs.clone()))
                    })
                    .await
                    .unwrap();
                for seq in 2..=60_u64 {
                    store.upsert_entry(lr_entry(seq, 1_000)).await.unwrap();
                }
                store.run_index_scan().await.unwrap();
                set_opening_balance(&store, SignedMsat(100_000)).await;

                state.lock().unwrap().fail_remove_at = Some(2);
                assert!(store.run_checkpoint_step(cap, 100).await.is_err());
                state.lock().unwrap().fail_remove_at = None;
                assert!(
                    store
                        .read_entry(ActivityId::ChannelClose(cc_id))
                        .await
                        .unwrap()
                        .is_some()
                );
                assert!(
                    kv.read_optional(PRIMARY, ACTIVITY_META_SECONDARY, &close_meta_key)
                        .await
                        .unwrap()
                        .is_some()
                );

                store.run_index_scan().await.unwrap();
                let outcome = store.run_checkpoint_step(cap, 200).await.unwrap();
                assert!(matches!(
                    outcome,
                    CheckpointStepOutcome::Pruned {
                        folded_count: 50,
                        ..
                    }
                ));
                assert_eq!(
                    store
                        .read_entry(ActivityId::ChannelClose(cc_id))
                        .await
                        .unwrap(),
                    None
                );
                assert_eq!(
                    kv.read_optional(PRIMARY, ACTIVITY_META_SECONDARY, &close_meta_key)
                        .await
                        .unwrap(),
                    None
                );
            });

            // Part B: legacy ResumeDelete with 505 ChannelClose entries (1010 deletes + 1 meta)
            // chunks at MAX_BATCH_OPS, keeping companion close_txs_<chan> in the same chunk and
            // writing cleared_meta only in the final chunk.
            let dir_b = TempDataDir::new("activity-legacy-resume-chunk");
            let batches = Arc::new(StdMutex::new(Vec::new()));
            let (_, kv) = SharedStore::pair(RecordingBatchStore {
                batches: Arc::clone(&batches),
                inner: open_sqlite(&dir_b),
            });
            block_on(async {
                init_schema(&kv, Network::Regtest, false).await.unwrap();
                let mut pending_delete = BTreeMap::new();
                let mut seed_ops = Vec::new();
                for i in 0..505_u16 {
                    let mut raw = [0_u8; 32];
                    raw[..2].copy_from_slice(&i.to_be_bytes());
                    let cid = ChannelId(raw);
                    let id = ActivityId::ChannelClose(cid);
                    pending_delete.insert(id, SignedMsat(-1_000));
                    seed_ops.push(put_op(
                        ACTIVITY_SECONDARY,
                        id.to_string(),
                        encode_activity_entry(&cc_entry(cid, 99_000)),
                    ));
                    seed_ops.push(put_op(
                        ACTIVITY_META_SECONDARY,
                        close_txs_key(cid),
                        encode_channel_close_txs(&close_txs),
                    ));
                    if seed_ops.len() >= 500 {
                        kv.write_batch_kv(std::mem::take(&mut seed_ops))
                            .await
                            .unwrap();
                    }
                }
                if !seed_ops.is_empty() {
                    kv.write_batch_kv(seed_ops).await.unwrap();
                }
                let legacy_meta = ActivityMeta {
                    opening_balance: Some(SignedMsat(1_000_000)),
                    checkpoint_balance: SignedMsat(-505_000),
                    checkpoint_count: 505,
                    updated_at_secs: 50,
                    pending_delete,
                };
                write_meta_raw(&kv, &legacy_meta).await.unwrap();
                batches.lock().unwrap().clear();

                let store = ActivityStore::new(kv.clone());
                assert_eq!(
                    store.resume_pending_delete(300).await.unwrap(),
                    ResumeOutcome::Deleted { count: 505 }
                );

                let recorded = batches.lock().unwrap().clone();
                assert_eq!(recorded.len(), 2, "1010 deletes + 1 meta spans 2 chunks");
                for (idx, chunk) in recorded.iter().enumerate() {
                    assert!(chunk.len() <= MAX_BATCH_OPS);
                    let is_last = idx + 1 == recorded.len();
                    let has_meta = chunk.iter().any(|op| {
                        matches!(
                            op,
                            BatchOp::Put {
                                secondary_namespace,
                                key,
                                ..
                            } if secondary_namespace == ACTIVITY_META_SECONDARY
                                && key == ACTIVITY_CHECKPOINT_KEY
                        )
                    });
                    assert_eq!(
                        has_meta, is_last,
                        "cleared_meta must be only in final chunk"
                    );
                    // Every cc_<hex> remove in this chunk has its companion close_txs_<hex> in the same chunk.
                    let cc_suffixes: BTreeSet<String> = chunk
                        .iter()
                        .filter_map(|op| match op {
                            BatchOp::Remove {
                                secondary_namespace,
                                key,
                                ..
                            } if secondary_namespace == ACTIVITY_SECONDARY => {
                                key.strip_prefix("cc_").map(str::to_string)
                            }
                            _ => None,
                        })
                        .collect();
                    let meta_suffixes: BTreeSet<String> = chunk
                        .iter()
                        .filter_map(|op| match op {
                            BatchOp::Remove {
                                secondary_namespace,
                                key,
                                ..
                            } if secondary_namespace == ACTIVITY_META_SECONDARY => {
                                key.strip_prefix("close_txs_").map(str::to_string)
                            }
                            _ => None,
                        })
                        .collect();
                    assert_eq!(cc_suffixes, meta_suffixes);
                }
                assert_eq!(
                    kv.list(PRIMARY, ACTIVITY_SECONDARY).await.unwrap(),
                    Vec::<String>::new()
                );
                assert_eq!(
                    kv.list(PRIMARY, ACTIVITY_META_SECONDARY).await.unwrap(),
                    vec![ACTIVITY_CHECKPOINT_KEY.to_string()]
                );
            });
        }

        #[test]
        #[expect(
            clippy::too_many_lines,
            reason = "defines cancellable batch store wrapper and tests prune cancellation + index rebuild"
        )]
        fn sqlite_cancelled_prune_batch_suspends_then_rebuilds_and_prunes() {
            struct ParkAfterPruneCommit {
                committed: Arc<Notify>,
                inner: SqliteStore,
                park_next_batch: Arc<AtomicBool>,
                release: Arc<Notify>,
            }
            impl KVStore for ParkAfterPruneCommit {
                fn read(
                    &self,
                    p: &str,
                    s: &str,
                    k: &str,
                ) -> impl Future<Output = Result<Vec<u8>, io::Error>> + 'static + Send
                {
                    self.inner.read(p, s, k)
                }
                fn write(
                    &self,
                    p: &str,
                    s: &str,
                    k: &str,
                    buf: Vec<u8>,
                ) -> impl Future<Output = Result<(), io::Error>> + 'static + Send {
                    self.inner.write(p, s, k, buf)
                }
                fn remove(
                    &self,
                    p: &str,
                    s: &str,
                    k: &str,
                    lazy: bool,
                ) -> impl Future<Output = Result<(), io::Error>> + 'static + Send {
                    self.inner.remove(p, s, k, lazy)
                }
                fn list(
                    &self,
                    p: &str,
                    s: &str,
                ) -> impl Future<Output = Result<Vec<String>, io::Error>> + 'static + Send
                {
                    self.inner.list(p, s)
                }
            }
            impl PaginatedKVStore for ParkAfterPruneCommit {
                fn list_paginated(
                    &self,
                    p: &str,
                    s: &str,
                    tok: Option<PageToken>,
                ) -> impl Future<Output = Result<PaginatedListResponse, io::Error>> + 'static + Send
                {
                    self.inner.list_paginated(p, s, tok)
                }
            }
            impl tender_ldk_engine::io::BatchKVStore for ParkAfterPruneCommit {
                fn write_batch(
                    &self,
                    ops: Vec<BatchOp>,
                ) -> impl Future<Output = io::Result<()>> + 'static + Send {
                    let park = self.park_next_batch.swap(false, Ordering::SeqCst);
                    let committed = Arc::clone(&self.committed);
                    let release = Arc::clone(&self.release);
                    let fut = self.inner.write_batch(ops);
                    async move {
                        fut.await?;
                        if park {
                            committed.notify_one();
                            release.notified().await;
                        }
                        Ok(())
                    }
                }
            }

            let dir = TempDataDir::new("activity-cancel-prune");
            let cap = MaxActivityEntries::new(50).unwrap();
            let committed = Arc::new(Notify::new());
            let release = Arc::new(Notify::new());
            let park_next_batch = Arc::new(AtomicBool::new(false));
            let (_, kv) = SharedStore::pair(ParkAfterPruneCommit {
                committed: Arc::clone(&committed),
                inner: open_sqlite(&dir),
                park_next_batch: Arc::clone(&park_next_batch),
                release: Arc::clone(&release),
            });
            block_on(async {
                init_schema(&kv, Network::Regtest, false).await.unwrap();
                let store = ActivityStore::new(kv);
                for seq in 1..=60_u64 {
                    store.upsert_entry(lr_entry(seq, 1_000)).await.unwrap();
                }
                store.run_index_scan().await.unwrap();
                set_opening_balance(&store, SignedMsat::ZERO).await;

                park_next_batch.store(true, Ordering::SeqCst);
                let store_bg = store.clone();
                let handle =
                    tokio::spawn(async move { store_bg.run_checkpoint_step(cap, 100).await });
                committed.notified().await;
                handle.abort();
                assert!(handle.await.unwrap_err().is_cancelled());

                // MetaWriteGuard invalidated both meta and index on drop.
                assert_eq!(
                    store.run_checkpoint_step(cap, 150).await.unwrap(),
                    CheckpointStepOutcome::SuspendedScanPending
                );

                // Rebuilding the index restores consistency and allows the next prune to succeed.
                store.run_index_scan().await.unwrap();
                assert_eq!(store.index_snapshot().await.entry_count, 10);
                for seq in 61..=115_u64 {
                    store.upsert_entry(lr_entry(seq, 1_000)).await.unwrap();
                }
                assert_eq!(
                    store.run_checkpoint_step(cap, 200).await.unwrap(),
                    CheckpointStepOutcome::Pruned {
                        folded_count: 50,
                        folded_delta: SignedMsat(50_000),
                    }
                );
                let snap = store.index_snapshot().await;
                assert_eq!(snap.entry_count, 15);
                assert_eq!(snap.meta.as_ref().unwrap().checkpoint_count, 100);
            });
        }
    }

    #[test]
    fn index_scan_ready_notifier_stores_permit_when_scan_finishes_before_await() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let store = ActivityStore::new(KvStore::in_memory());
            let task = IndexScanTask::default();
            let ready = task.ready_notifier();
            task.spawn(&Handle::current(), store.clone(), "test index scan");
            // Wait for the scan task itself to finish before Phase 2 ever polls `notified()`.
            let handle = task.handle.lock().unwrap().take().unwrap();
            handle.await.unwrap();
            assert!(store.index_snapshot().await.index_ready);
            // Even after the scan task has exited, awaiting `notified()` must observe the stored
            // permit rather than hanging forever.
            tokio::time::timeout(Duration::from_secs(1), ready.notified())
                .await
                .expect("IndexScanTask ready permit must wake a later Phase 2 waiter");
        });
    }
}
