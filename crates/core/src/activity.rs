//! Spec 01, The API: opaque cursors and outbound send failure codes. Spec 03, The balance:
//! pending balance parts.

use std::cmp::{Ordering, Reverse};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::num::NonZeroUsize;
use std::str::FromStr;

use bitcoin::hashes::Hash as _;
use bitcoin::{OutPoint, Txid};
use lightning::events::PaymentFailureReason;
use lightning::ln::channelmanager::PaymentId;
use lightning::ln::types::ChannelId;
use lightning::types::payment::PaymentHash;

use crate::amount::{Msat, Sat};
use crate::balance::PendingPart;
use crate::hex::{decode_lower_into, fmt_lower};

pub use crate::cursor::{ActivityCursor, CursorError};
pub use crate::onchain_send::OnchainSendId;

/// Block depth (`ANTI_REORG_DELAY`) at which confirmed on-chain entries finalize.
pub const FINALIZATION_DEPTH: u32 = 6;
/// Maximum non-folded `Unattributed` entries before new residuals coalesce into the newest one.
pub const MAX_UNATTRIBUTED_ENTRIES: usize = 32;
/// Number of oldest foldable entries folded per checkpoint batch.
pub const PRUNE_BATCH: usize = 50;

/// Configured cap on retained activity entries before checkpointing folds older ones.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct MaxActivityEntries(NonZeroUsize);

/// A [`MaxActivityEntries`] value below [`MaxActivityEntries::MIN`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error(
    "max_activity_entries of {entries} is below the minimum of {}",
    MaxActivityEntries::MIN
)]
pub struct MaxActivityEntriesTooLow {
    pub entries: usize,
}

impl MaxActivityEntries {
    pub const DEFAULT: usize = 10_000;
    pub const MIN: usize = 50;
    const DEFAULT_NONZERO: NonZeroUsize = NonZeroUsize::MIN.saturating_add(Self::DEFAULT - 1);

    /// # Errors
    ///
    /// Returns [`MaxActivityEntriesTooLow`] when `entries` is below [`Self::MIN`].
    pub const fn new(entries: usize) -> Result<Self, MaxActivityEntriesTooLow> {
        match NonZeroUsize::new(entries) {
            Some(value) if value.get() >= Self::MIN => Ok(Self(value)),
            _ => Err(MaxActivityEntriesTooLow { entries }),
        }
    }

    pub const fn get(self) -> usize {
        self.0.get()
    }
}

impl Default for MaxActivityEntries {
    fn default() -> Self {
        Self(Self::DEFAULT_NONZERO)
    }
}

impl fmt::Display for MaxActivityEntries {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} entries", self.0)
    }
}

/// Signed balance delta in millisatoshis.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct SignedMsat(pub i128);

impl SignedMsat {
    pub const ZERO: Self = Self(0);

    pub const fn checked_add(self, rhs: Self) -> Option<Self> {
        match self.0.checked_add(rhs.0) {
            Some(value) => Some(Self(value)),
            None => None,
        }
    }

    pub const fn checked_sub(self, rhs: Self) -> Option<Self> {
        match self.0.checked_sub(rhs.0) {
            Some(value) => Some(Self(value)),
            None => None,
        }
    }

    pub const fn neg_msat(amount: Msat) -> Self {
        Self(-(amount.0 as i128))
    }
}

impl From<Msat> for SignedMsat {
    fn from(amount: Msat) -> Self {
        Self(i128::from(amount.0))
    }
}

impl From<Sat> for SignedMsat {
    fn from(amount: Sat) -> Self {
        Self(i128::from(Msat::from(amount).0))
    }
}

impl fmt::Display for SignedMsat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} msat", self.0)
    }
}

/// Activity arithmetic operation that overflowed or underflowed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ArithmeticOp {
    AccountedSum,
    AccountingResidual,
    ChannelCloseDelta,
    ChannelCloseLoss,
    CheckpointBalanceAdd,
    CheckpointBalanceSub,
    EntriesDeltaSum,
    FoldedBatchDelta,
    OpeningBalance,
    Phase1SettledSumSub,
    SettledDeltaAdjustment,
}

impl fmt::Display for ArithmeticOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::AccountedSum => "accounted_sum",
            Self::AccountingResidual => "accounting_residual",
            Self::ChannelCloseDelta => "channel_close_delta",
            Self::ChannelCloseLoss => "channel_close_loss",
            Self::CheckpointBalanceAdd => "checkpoint_balance_add",
            Self::CheckpointBalanceSub => "checkpoint_balance_sub",
            Self::EntriesDeltaSum => "entries_delta_sum",
            Self::FoldedBatchDelta => "folded_batch_delta",
            Self::OpeningBalance => "opening_balance",
            Self::Phase1SettledSumSub => "phase1_settled_sum_sub",
            Self::SettledDeltaAdjustment => "settled_delta_adjustment",
        };
        f.write_str(name)
    }
}

/// Overflow or underflow in signed msat or checkpoint-count accounting.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum ActivityArithmeticError {
    #[error("checkpoint count overflow adding {added} to {count}")]
    CountOverflow { added: u64, count: u64 },
    #[error("checkpoint count underflow decrementing {count}")]
    CountUnderflow { count: u64 },
    #[error("signed msat overflow in {operation} with {lhs} and {rhs}")]
    SignedOverflow {
        lhs: SignedMsat,
        operation: ArithmeticOp,
        rhs: SignedMsat,
    },
}

const fn checked_add_signed(
    lhs: SignedMsat,
    rhs: SignedMsat,
    operation: ArithmeticOp,
) -> Result<SignedMsat, ActivityArithmeticError> {
    match lhs.checked_add(rhs) {
        Some(value) => Ok(value),
        None => Err(ActivityArithmeticError::SignedOverflow {
            lhs,
            operation,
            rhs,
        }),
    }
}

const fn checked_sub_signed(
    lhs: SignedMsat,
    rhs: SignedMsat,
    operation: ArithmeticOp,
) -> Result<SignedMsat, ActivityArithmeticError> {
    match lhs.checked_sub(rhs) {
        Some(value) => Ok(value),
        None => Err(ActivityArithmeticError::SignedOverflow {
            lhs,
            operation,
            rhs,
        }),
    }
}

/// Error summing net deltas across activity entries.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum EntriesSumError {
    #[error(transparent)]
    Arithmetic(#[from] ActivityArithmeticError),
    #[error("activity entry {id} has an unknown net delta")]
    UnknownDelta { id: ActivityId },
}

/// Result of pricing an activity entry's net contribution to the wallet balance.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Priced {
    Known(SignedMsat),
    Unknown,
}

/// Identifier of a user-initiated splice-in attempt.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct UserSpliceId(pub u128);

impl fmt::Display for UserSpliceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt_lower(f, &self.0.to_be_bytes())
    }
}

/// Monotonic identifier of an `Unattributed` reconciliation episode.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct UnattributedId(pub u64);

impl fmt::Display for UnattributedId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt_lower(f, &self.0.to_be_bytes())
    }
}

/// Error parsing a prefixed lowercase-hex [`ActivityId`].
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum ActivityIdError {
    #[error("activity key {key:?} contains invalid hex byte 0x{byte:02x} at offset {offset}")]
    InvalidHex {
        byte: u8,
        key: String,
        offset: usize,
    },
    #[error("activity key {key:?} is missing a '<prefix>_' delimiter")]
    MissingPrefix { key: String },
    #[error("activity key {key:?} has unknown prefix {prefix:?}")]
    UnknownPrefix { key: String, prefix: String },
    #[error("activity key {key:?} has {found} hex bytes, expected {expected}")]
    WrongHexLength {
        expected: usize,
        found: usize,
        key: String,
    },
}

/// Typed storage key in `tender/activity/<id>` with disjoint lowercase-ASCII prefixes.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ActivityId {
    AnchorBump(Txid),
    ChannelClose(ChannelId),
    LnReceive(PaymentId),
    LnSend(PaymentId),
    OnchainDeposit(PaymentId),
    OnchainSend(OnchainSendId),
    SpliceIn(UserSpliceId),
    Unattributed(UnattributedId),
}

impl ActivityId {
    pub const fn prefix(self) -> &'static str {
        match self {
            Self::AnchorBump(_) => "ab",
            Self::ChannelClose(_) => "cc",
            Self::LnReceive(_) => "lr",
            Self::LnSend(_) => "ls",
            Self::OnchainDeposit(_) => "od",
            Self::OnchainSend(_) => "os",
            Self::SpliceIn(_) => "si",
            Self::Unattributed(_) => "un",
        }
    }

    fn sort_key(self) -> (u8, [u8; 32]) {
        match self {
            Self::AnchorBump(txid) => {
                // Reverse to match Bitcoin display-order hex used by `Display`.
                let mut bytes = *txid.as_byte_array();
                bytes.reverse();
                (0, bytes)
            }
            Self::ChannelClose(id) => (1, id.0),
            Self::LnReceive(id) => (2, id.0),
            Self::LnSend(id) => (3, id.0),
            Self::OnchainDeposit(id) => (4, id.0),
            Self::OnchainSend(id) => (5, id.0),
            Self::SpliceIn(id) => {
                let mut bytes = [0_u8; 32];
                let raw = id.0.to_be_bytes();
                for (dst, src) in bytes.iter_mut().zip(raw) {
                    *dst = src;
                }
                (6, bytes)
            }
            Self::Unattributed(id) => {
                let mut bytes = [0_u8; 32];
                let raw = id.0.to_be_bytes();
                for (dst, src) in bytes.iter_mut().zip(raw) {
                    *dst = src;
                }
                (7, bytes)
            }
        }
    }
}

impl Ord for ActivityId {
    fn cmp(&self, other: &Self) -> Ordering {
        self.sort_key().cmp(&other.sort_key())
    }
}

impl PartialOrd for ActivityId {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for ActivityId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.prefix())?;
        f.write_str("_")?;
        match self {
            Self::AnchorBump(txid) => write!(f, "{txid}"),
            Self::ChannelClose(id) => fmt_lower(f, &id.0),
            Self::LnReceive(id) | Self::LnSend(id) | Self::OnchainDeposit(id) => {
                fmt_lower(f, &id.0)
            }
            Self::OnchainSend(id) => fmt::Display::fmt(id, f),
            Self::SpliceIn(id) => fmt::Display::fmt(id, f),
            Self::Unattributed(id) => fmt::Display::fmt(id, f),
        }
    }
}

impl FromStr for ActivityId {
    type Err = ActivityIdError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (prefix, hex) = s
            .split_once('_')
            .ok_or_else(|| ActivityIdError::MissingPrefix { key: s.to_string() })?;
        match prefix {
            "ab" => {
                let mut bytes = decode_fixed_lower_hex::<32>(s, hex)?;
                // Bitcoin displays txids byte-reversed relative to internal consensus order.
                bytes.reverse();
                Ok(Self::AnchorBump(Txid::from_byte_array(bytes)))
            }
            "cc" => decode_fixed_lower_hex::<32>(s, hex)
                .map(|bytes| Self::ChannelClose(ChannelId(bytes))),
            "lr" => {
                decode_fixed_lower_hex::<32>(s, hex).map(|bytes| Self::LnReceive(PaymentId(bytes)))
            }
            "ls" => {
                decode_fixed_lower_hex::<32>(s, hex).map(|bytes| Self::LnSend(PaymentId(bytes)))
            }
            "od" => decode_fixed_lower_hex::<32>(s, hex)
                .map(|bytes| Self::OnchainDeposit(PaymentId(bytes))),
            "os" => decode_fixed_lower_hex::<32>(s, hex)
                .map(|bytes| Self::OnchainSend(OnchainSendId(bytes))),
            "si" => decode_fixed_lower_hex::<16>(s, hex)
                .map(|bytes| Self::SpliceIn(UserSpliceId(u128::from_be_bytes(bytes)))),
            "un" => decode_fixed_lower_hex::<8>(s, hex)
                .map(|bytes| Self::Unattributed(UnattributedId(u64::from_be_bytes(bytes)))),
            _ => Err(ActivityIdError::UnknownPrefix {
                key: s.to_string(),
                prefix: prefix.to_string(),
            }),
        }
    }
}

fn decode_fixed_lower_hex<const N: usize>(
    key: &str,
    hex: &str,
) -> Result<[u8; N], ActivityIdError> {
    let expected = N * 2;
    let found = hex.len();
    if found != expected {
        return Err(ActivityIdError::WrongHexLength {
            expected,
            found,
            key: key.to_string(),
        });
    }
    let mut out = [0_u8; N];
    decode_lower_into(hex, &mut out).map_err(|(byte, offset)| ActivityIdError::InvalidHex {
        byte,
        key: key.to_string(),
        offset,
    })?;
    Ok(out)
}

/// Unified status projected across all activity kinds.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum ActivityStatus {
    Failed,
    Pending,
    Settled,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum CloseActivityStatus {
    Closing,
    Settled,
}

/// Close classification; only cooperative closes may carry a pre-close local balance.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ClosingType {
    Cooperative { channel_balance: Option<Msat> },
    LocalForce,
    Other,
    RemoteForce,
    Revoked,
}

impl ClosingType {
    pub const fn channel_balance(self) -> Option<Msat> {
        match self {
            Self::Cooperative { channel_balance } => channel_balance,
            Self::LocalForce | Self::Other | Self::RemoteForce | Self::Revoked => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum LnSendActivityStatus {
    Failed,
    Pending,
    Settled,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum OnchainActivityStatus {
    Confirmed,
    Conflicted,
    Unconfirmed,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum OnchainSendActivityStatus {
    Confirmed,
    Confirming,
    Conflicted,
    Failed,
    Negotiating,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum SpliceInActivityStatus {
    Confirmed,
    Conflicted,
    Failed,
    Unconfirmed,
}

/// Outbound Lightning send failure reason matching LDK's `PaymentFailureReason`.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum SendFailure {
    BlindedPathCreationFailed,
    InvoiceRequestExpired,
    InvoiceRequestRejected,
    PaymentExpired,
    RecipientRejected,
    RetriesExhausted,
    RouteNotFound,
    UnexpectedError,
    Unknown,
    UnknownRequiredFeatures,
    UserAbandoned,
}

impl SendFailure {
    const EVERY: [Self; 11] = [
        Self::BlindedPathCreationFailed,
        Self::InvoiceRequestExpired,
        Self::InvoiceRequestRejected,
        Self::PaymentExpired,
        Self::RecipientRejected,
        Self::RetriesExhausted,
        Self::RouteNotFound,
        Self::UnexpectedError,
        Self::Unknown,
        Self::UnknownRequiredFeatures,
        Self::UserAbandoned,
    ];

    pub const fn code(self) -> &'static str {
        match self {
            Self::BlindedPathCreationFailed => "blinded_path_creation_failed",
            Self::InvoiceRequestExpired => "invoice_request_expired",
            Self::InvoiceRequestRejected => "invoice_request_rejected",
            Self::PaymentExpired => "payment_expired",
            Self::RecipientRejected => "recipient_rejected",
            Self::RetriesExhausted => "retries_exhausted",
            Self::RouteNotFound => "route_not_found",
            Self::UnexpectedError => "unexpected_error",
            Self::Unknown => "unknown",
            Self::UnknownRequiredFeatures => "unknown_required_features",
            Self::UserAbandoned => "user_abandoned",
        }
    }
}

impl From<PaymentFailureReason> for SendFailure {
    fn from(reason: PaymentFailureReason) -> Self {
        match reason {
            PaymentFailureReason::BlindedPathCreationFailed => Self::BlindedPathCreationFailed,
            PaymentFailureReason::InvoiceRequestExpired => Self::InvoiceRequestExpired,
            PaymentFailureReason::InvoiceRequestRejected => Self::InvoiceRequestRejected,
            PaymentFailureReason::PaymentExpired => Self::PaymentExpired,
            PaymentFailureReason::RecipientRejected => Self::RecipientRejected,
            PaymentFailureReason::RetriesExhausted => Self::RetriesExhausted,
            PaymentFailureReason::RouteNotFound => Self::RouteNotFound,
            PaymentFailureReason::UnexpectedError => Self::UnexpectedError,
            PaymentFailureReason::UnknownRequiredFeatures => Self::UnknownRequiredFeatures,
            PaymentFailureReason::UserAbandoned => Self::UserAbandoned,
        }
    }
}

impl From<Option<PaymentFailureReason>> for SendFailure {
    fn from(reason: Option<PaymentFailureReason>) -> Self {
        reason.map_or(Self::Unknown, Self::from)
    }
}

impl fmt::Display for SendFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

/// Text that is not a known [`SendFailure`] code.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[error("{0:?} is not a known outbound send failure reason")]
pub struct NotSendFailure(pub String);

impl FromStr for SendFailure {
    type Err = NotSendFailure;

    fn from_str(code: &str) -> Result<Self, Self::Err> {
        Self::EVERY
            .into_iter()
            .find(|failure| failure.code() == code)
            .ok_or_else(|| NotSendFailure(code.to_string()))
    }
}

/// Kind-specific payload for one activity feed entry.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ActivityKind {
    AnchorBump {
        channel_id: Option<ChannelId>,
        confirmations: u32,
        fee: Option<Msat>,
        is_canonical: bool,
        status: OnchainActivityStatus,
        txid: Txid,
    },
    ChannelClose {
        channel_id: ChannelId,
        claimed: SignedMsat,
        closing_type: ClosingType,
        fee: Option<Msat>,
        funding_txo: Option<OutPoint>,
        status: CloseActivityStatus,
        unlock_height: Option<u32>,
    },
    LnReceive {
        amount: Msat,
        fee: Msat,
        payment_hash: PaymentHash,
        payment_id: PaymentId,
    },
    LnSend {
        amount: Msat,
        failure: Option<SendFailure>,
        fee: Option<Msat>,
        /// `None` until a BOLT 12 send has its invoice.
        payment_hash: Option<PaymentHash>,
        payment_id: PaymentId,
        status: LnSendActivityStatus,
    },
    OnchainDeposit {
        amount: Msat,
        confirmations: u32,
        in_balance: bool,
        payment_id: PaymentId,
        status: OnchainActivityStatus,
        txid: Txid,
    },
    OnchainSend {
        address: String,
        amount: Option<Msat>,
        confirmations: u32,
        fee: Option<Msat>,
        id: OnchainSendId,
        is_canonical: bool,
        returned_to_wallet: Msat,
        status: OnchainSendActivityStatus,
        txid: Option<Txid>,
    },
    SpliceIn {
        added: Msat,
        confirmations: u32,
        fee: Msat,
        status: SpliceInActivityStatus,
        txid: Option<Txid>,
        user_splice_id: UserSpliceId,
    },
    Unattributed {
        delta: SignedMsat,
        episode: UnattributedId,
    },
}

impl ActivityKind {
    pub const fn id(&self) -> ActivityId {
        match self {
            Self::AnchorBump { txid, .. } => ActivityId::AnchorBump(*txid),
            Self::ChannelClose { channel_id, .. } => ActivityId::ChannelClose(*channel_id),
            Self::LnReceive { payment_id, .. } => ActivityId::LnReceive(*payment_id),
            Self::LnSend { payment_id, .. } => ActivityId::LnSend(*payment_id),
            Self::OnchainDeposit { payment_id, .. } => ActivityId::OnchainDeposit(*payment_id),
            Self::OnchainSend { id, .. } => ActivityId::OnchainSend(*id),
            Self::SpliceIn { user_splice_id, .. } => ActivityId::SpliceIn(*user_splice_id),
            Self::Unattributed { episode, .. } => ActivityId::Unattributed(*episode),
        }
    }

    pub const fn status(&self) -> ActivityStatus {
        match self {
            Self::AnchorBump { status, .. } | Self::OnchainDeposit { status, .. } => match status {
                OnchainActivityStatus::Confirmed => ActivityStatus::Settled,
                OnchainActivityStatus::Conflicted => ActivityStatus::Failed,
                OnchainActivityStatus::Unconfirmed => ActivityStatus::Pending,
            },
            Self::ChannelClose { status, .. } => match status {
                CloseActivityStatus::Closing => ActivityStatus::Pending,
                CloseActivityStatus::Settled => ActivityStatus::Settled,
            },
            Self::LnReceive { .. } | Self::Unattributed { .. } => ActivityStatus::Settled,
            Self::LnSend { status, .. } => match status {
                LnSendActivityStatus::Failed => ActivityStatus::Failed,
                LnSendActivityStatus::Pending => ActivityStatus::Pending,
                LnSendActivityStatus::Settled => ActivityStatus::Settled,
            },
            Self::OnchainSend { status, .. } => match status {
                OnchainSendActivityStatus::Confirmed => ActivityStatus::Settled,
                OnchainSendActivityStatus::Confirming | OnchainSendActivityStatus::Negotiating => {
                    ActivityStatus::Pending
                }
                OnchainSendActivityStatus::Conflicted | OnchainSendActivityStatus::Failed => {
                    ActivityStatus::Failed
                }
            },
            Self::SpliceIn { status, .. } => match status {
                SpliceInActivityStatus::Confirmed => ActivityStatus::Settled,
                SpliceInActivityStatus::Conflicted | SpliceInActivityStatus::Failed => {
                    ActivityStatus::Failed
                }
                SpliceInActivityStatus::Unconfirmed => ActivityStatus::Pending,
            },
        }
    }

    /// Exact net wallet-balance contribution in msat once priced.
    ///
    /// # Errors
    ///
    /// Returns [`ActivityArithmeticError::SignedOverflow`] if a channel close delta overflows `i128`.
    pub fn net_delta(&self, finalized: bool) -> Result<Priced, ActivityArithmeticError> {
        match self {
            Self::AnchorBump {
                fee,
                is_canonical,
                status,
                ..
            } => Ok(anchor_bump_net_delta(
                *fee,
                *is_canonical,
                *status,
                finalized,
            )),
            Self::ChannelClose {
                claimed,
                closing_type,
                fee,
                status,
                ..
            } => channel_close_outcome(*closing_type, *claimed, *fee, *status, finalized)
                .map(|outcome| outcome.net_delta),
            Self::LnReceive { amount, .. } => Ok(Priced::Known(SignedMsat::from(*amount))),
            Self::LnSend {
                amount,
                fee,
                status,
                ..
            } => Ok(ln_send_net_delta(*amount, *fee, *status, finalized)),
            Self::OnchainDeposit {
                amount,
                in_balance,
                status,
                ..
            } => Ok(match status {
                OnchainActivityStatus::Confirmed => Priced::Known(SignedMsat::from(*amount)),
                OnchainActivityStatus::Unconfirmed if *in_balance => {
                    Priced::Known(SignedMsat::from(*amount))
                }
                OnchainActivityStatus::Conflicted | OnchainActivityStatus::Unconfirmed => {
                    Priced::Known(SignedMsat::ZERO)
                }
            }),
            Self::OnchainSend {
                amount,
                confirmations,
                fee,
                is_canonical,
                returned_to_wallet,
                status,
                ..
            } => Ok(onchain_send_net_delta(
                *amount,
                *fee,
                *returned_to_wallet,
                *confirmations,
                *is_canonical,
                *status,
                finalized,
            )),
            Self::SpliceIn { fee, status, .. } => Ok(match status {
                SpliceInActivityStatus::Confirmed | SpliceInActivityStatus::Unconfirmed => {
                    Priced::Known(SignedMsat::neg_msat(*fee))
                }
                SpliceInActivityStatus::Conflicted | SpliceInActivityStatus::Failed => {
                    Priced::Known(SignedMsat::ZERO)
                }
            }),
            Self::Unattributed { delta, .. } => Ok(Priced::Known(*delta)),
        }
    }

    /// Cooperative close loss (`pre_close - claimed - fee`) once settled.
    ///
    /// # Errors
    ///
    /// Returns [`ActivityArithmeticError::SignedOverflow`] if the subtraction overflows `i128`.
    pub fn close_loss(&self) -> Result<Option<SignedMsat>, ActivityArithmeticError> {
        match self {
            Self::ChannelClose {
                claimed,
                closing_type,
                fee,
                status,
                ..
            } => channel_close_outcome(*closing_type, *claimed, *fee, *status, false)
                .map(|outcome| outcome.close_loss),
            Self::AnchorBump { .. }
            | Self::LnReceive { .. }
            | Self::LnSend { .. }
            | Self::OnchainDeposit { .. }
            | Self::OnchainSend { .. }
            | Self::SpliceIn { .. }
            | Self::Unattributed { .. } => Ok(None),
        }
    }
}

fn anchor_bump_net_delta(
    fee: Option<Msat>,
    is_canonical: bool,
    status: OnchainActivityStatus,
    finalized: bool,
) -> Priced {
    let price = || match fee {
        Some(cost) => Priced::Known(SignedMsat::neg_msat(cost)),
        None if finalized => Priced::Known(SignedMsat::ZERO),
        None => Priced::Unknown,
    };
    match status {
        OnchainActivityStatus::Confirmed => price(),
        OnchainActivityStatus::Unconfirmed if is_canonical => price(),
        OnchainActivityStatus::Conflicted | OnchainActivityStatus::Unconfirmed => {
            Priced::Known(SignedMsat::ZERO)
        }
    }
}

fn ln_send_net_delta(
    amount: Msat,
    fee: Option<Msat>,
    status: LnSendActivityStatus,
    finalized: bool,
) -> Priced {
    match (status, fee) {
        (LnSendActivityStatus::Failed | LnSendActivityStatus::Pending, _) => {
            Priced::Known(SignedMsat::ZERO)
        }
        (LnSendActivityStatus::Settled, Some(routing_fee)) => {
            let total = i128::from(amount.0) + i128::from(routing_fee.0);
            Priced::Known(SignedMsat(-total))
        }
        (LnSendActivityStatus::Settled, None) if finalized => Priced::Known(SignedMsat::ZERO),
        (LnSendActivityStatus::Settled, None) => Priced::Unknown,
    }
}

fn onchain_send_net_delta(
    amount: Option<Msat>,
    fee: Option<Msat>,
    returned_to_wallet: Msat,
    confirmations: u32,
    is_canonical: bool,
    status: OnchainSendActivityStatus,
    finalized: bool,
) -> Priced {
    let price = || match (amount, fee) {
        (Some(sent), Some(tx_fee)) => {
            let delta =
                -(i128::from(sent.0) + i128::from(tx_fee.0)) + i128::from(returned_to_wallet.0);
            Priced::Known(SignedMsat(delta))
        }
        _ if finalized || confirmations >= FINALIZATION_DEPTH => Priced::Known(SignedMsat::ZERO),
        _ => Priced::Unknown,
    };
    match status {
        OnchainSendActivityStatus::Confirmed => price(),
        OnchainSendActivityStatus::Confirming if is_canonical => price(),
        OnchainSendActivityStatus::Confirming
        | OnchainSendActivityStatus::Conflicted
        | OnchainSendActivityStatus::Failed
        | OnchainSendActivityStatus::Negotiating => Priced::Known(SignedMsat::ZERO),
    }
}

/// Computes an anchor bump's wallet cost from BDK `sent_and_received`; `None` if `sent < received`.
pub fn anchor_bump_fee(sent: Sat, received: Sat) -> Option<Msat> {
    sent.0.checked_sub(received.0).map(Sat).map(Msat::from)
}

/// Value returned to the wallet by a direct self-send, excluding normal change.
/// Clamps at `0..=u64::MAX` msat; real Bitcoin amounts never saturate this bound.
pub fn direct_send_returned_to_wallet(amount: Msat, fee: Msat, sent: Sat, received: Sat) -> Msat {
    let outflow = i128::from(amount.0) + i128::from(fee.0);
    let wallet_debit = i128::from(Msat::from(sent).0) - i128::from(Msat::from(received).0);
    let returned = outflow.saturating_sub(wallet_debit).max(0);
    Msat(u64::try_from(returned).unwrap_or(u64::MAX))
}

/// Value returned to the wallet by a pure splice-out (BDK `sent == 0`).
pub fn splice_out_returned_to_wallet(received: Sat) -> Msat {
    Msat::from(received)
}

/// Exact balance and loss accounting for a channel close.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ChannelCloseOutcome {
    pub channel_balance: Option<Msat>,
    pub close_loss: Option<SignedMsat>,
    pub net_delta: Priced,
}

/// Computes `channel_balance`, `close_loss` (settled cooperative closes only), and `net_delta`.
///
/// # Errors
///
/// Returns [`ActivityArithmeticError::SignedOverflow`] if signed subtraction overflows `i128`.
pub fn channel_close_outcome(
    closing_type: ClosingType,
    claimed: SignedMsat,
    fee: Option<Msat>,
    status: CloseActivityStatus,
    finalized: bool,
) -> Result<ChannelCloseOutcome, ActivityArithmeticError> {
    let channel_balance = closing_type.channel_balance();
    let (close_loss, net_delta) = match status {
        CloseActivityStatus::Closing => (None, Priced::Known(SignedMsat::ZERO)),
        CloseActivityStatus::Settled => {
            let loss = match (channel_balance, fee) {
                (Some(pre), Some(tx_fee)) => {
                    let after_claim = checked_sub_signed(
                        SignedMsat::from(pre),
                        claimed,
                        ArithmeticOp::ChannelCloseLoss,
                    )?;
                    Some(checked_sub_signed(
                        after_claim,
                        SignedMsat::from(tx_fee),
                        ArithmeticOp::ChannelCloseLoss,
                    )?)
                }
                _ => None,
            };
            let delta = match (channel_balance, fee) {
                (Some(pre), _) => Priced::Known(checked_sub_signed(
                    claimed,
                    SignedMsat::from(pre),
                    ArithmeticOp::ChannelCloseDelta,
                )?),
                (None, Some(tx_fee)) => Priced::Known(SignedMsat::neg_msat(tx_fee)),
                (None, None) if finalized => Priced::Known(SignedMsat::ZERO),
                (None, None) => Priced::Unknown,
            };
            (loss, delta)
        }
    };
    Ok(ChannelCloseOutcome {
        channel_balance,
        close_loss,
        net_delta,
    })
}

/// Signed adjustment to apply to `settled_sum` when a late sweep updates a settled entry.
///
/// # Errors
///
/// Returns [`ActivityArithmeticError::SignedOverflow`] if `new_delta - old_delta` overflows `i128`.
pub const fn settled_delta_adjustment(
    old_delta: SignedMsat,
    new_delta: SignedMsat,
) -> Result<SignedMsat, ActivityArithmeticError> {
    checked_sub_signed(new_delta, old_delta, ArithmeticOp::SettledDeltaAdjustment)
}

/// One persisted entry in the activity feed; its [`ActivityId`] is derived from `kind`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ActivityEntry {
    pub created_at_secs: u64,
    pub finalized: bool,
    pub kind: ActivityKind,
}

impl ActivityEntry {
    pub const fn id(&self) -> ActivityId {
        self.kind.id()
    }

    pub const fn status(&self) -> ActivityStatus {
        self.kind.status()
    }

    /// # Errors
    ///
    /// Returns [`ActivityArithmeticError::SignedOverflow`] if computing `kind`'s delta overflows.
    pub fn net_delta(&self) -> Result<Priced, ActivityArithmeticError> {
        self.kind.net_delta(self.finalized)
    }

    /// Eligible to fold into the checkpoint; never folds a `Pending` entry.
    pub const fn is_foldable(&self) -> bool {
        let failed_ln_send = matches!(
            self.kind,
            ActivityKind::LnSend {
                status: LnSendActivityStatus::Failed,
                ..
            }
        );
        (self.finalized || failed_ln_send) && !matches!(self.status(), ActivityStatus::Pending)
    }
}

/// Checkpoint metadata returned on the final page of `GET /activity`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CheckpointSummary {
    pub opening_balance: Option<SignedMsat>,
    pub checkpoint_balance: SignedMsat,
    pub checkpoint_count: u64,
    pub updated_at_secs: u64,
}

/// One cursor-paginated page of activity entries.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ActivityPage<E = ActivityEntry> {
    pub entries: Vec<E>,
    pub checkpoint: Option<CheckpointSummary>,
    pub next: Option<ActivityCursor>,
}

/// One channel's input contribution to a multi-channel batch sweep transaction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BatchSweepInput {
    pub channel_id: ChannelId,
    pub amount: Sat,
}

/// Pro-rata fee and net claimed allocation for one channel in a batch sweep.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BatchSweepAllocation {
    pub channel_id: ChannelId,
    pub input: Sat,
    pub fee: Sat,
    pub claimed: SignedMsat,
}

/// Splits a multi-channel batch sweep fee pro rata using largest-remainder rounding.
/// Real Bitcoin amounts (<= 21M BTC) never saturate the intermediate `u128`/`i128` sums.
pub fn split_batch_sweep_fee(
    inputs: &[BatchSweepInput],
    total_fee: Sat,
) -> Vec<BatchSweepAllocation> {
    let merged: BTreeMap<[u8; 32], (ChannelId, u128)> =
        inputs.iter().fold(BTreeMap::new(), |mut acc, item| {
            acc.entry(item.channel_id.0)
                .and_modify(|(_, sum)| *sum = sum.saturating_add(u128::from(item.amount.0)))
                .or_insert((item.channel_id, u128::from(item.amount.0)));
            acc
        });
    if merged.is_empty() {
        return Vec::new();
    }
    let total_input: u128 = merged
        .values()
        .fold(0_u128, |sum, (_, amount)| sum.saturating_add(*amount));
    let fee_total = u128::from(total_fee.0);
    let count = u128::try_from(merged.len()).unwrap_or(u128::MAX);

    let mut shares: Vec<(ChannelId, u128, u128, u128)> = merged
        .into_values()
        .map(|(channel_id, amount)| {
            let numerator = amount.saturating_mul(fee_total);
            let (base, rem) = numerator
                .checked_div(total_input)
                .zip(numerator.checked_rem(total_input))
                .unwrap_or((fee_total / count, fee_total % count));
            (channel_id, amount, base, rem)
        })
        .collect();

    let allocated: u128 = shares
        .iter()
        .fold(0_u128, |sum, (_, _, base, _)| sum.saturating_add(*base));
    let leftover = usize::try_from(fee_total.saturating_sub(allocated)).unwrap_or(usize::MAX);

    let mut order: Vec<(usize, u128, [u8; 32])> = shares
        .iter()
        .enumerate()
        .map(|(idx, (channel_id, _, _, rem))| (idx, *rem, channel_id.0))
        .collect();
    order.sort_by_key(|&(_, rem, id)| (Reverse(rem), id));
    for (idx, _, _) in order.into_iter().take(leftover) {
        if let Some((_, _, fee, _)) = shares.get_mut(idx) {
            *fee = fee.saturating_add(1);
        }
    }

    shares
        .into_iter()
        .map(|(channel_id, input_u128, fee_u128, _)| {
            let input = Sat(u64::try_from(input_u128).unwrap_or(u64::MAX));
            let fee = Sat(u64::try_from(fee_u128).unwrap_or(u64::MAX));
            let claimed_msat = i128::try_from(input_u128)
                .unwrap_or(i128::MAX)
                .saturating_mul(1_000)
                - i128::try_from(fee_u128)
                    .unwrap_or(i128::MAX)
                    .saturating_mul(1_000);
            BatchSweepAllocation {
                channel_id,
                input,
                fee,
                claimed: SignedMsat(claimed_msat),
            }
        })
        .collect()
}

/// Phase state of `tender/activity_meta/checkpoint`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CheckpointState<'a> {
    Idle,
    PendingDelete(&'a BTreeMap<ActivityId, SignedMsat>),
}

/// Persisted checkpoint and upgrade baseline state stored in `tender/activity_meta/checkpoint`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ActivityMeta {
    pub opening_balance: Option<SignedMsat>,
    pub checkpoint_balance: SignedMsat,
    pub checkpoint_count: u64,
    pub updated_at_secs: u64,
    pub pending_delete: BTreeMap<ActivityId, SignedMsat>,
}

impl ActivityMeta {
    pub fn checkpoint_state(&self) -> CheckpointState<'_> {
        if self.pending_delete.is_empty() {
            CheckpointState::Idle
        } else {
            CheckpointState::PendingDelete(&self.pending_delete)
        }
    }

    pub const fn summary(&self) -> Option<CheckpointSummary> {
        if self.opening_balance.is_none() && self.checkpoint_count == 0 {
            return None;
        }
        Some(CheckpointSummary {
            opening_balance: self.opening_balance,
            checkpoint_balance: self.checkpoint_balance,
            checkpoint_count: self.checkpoint_count,
            updated_at_secs: self.updated_at_secs,
        })
    }
}

/// Reverses a pending checkpoint fold for `id` when the key is reused before Phase 2 deletes it.
/// Callers must persist the updated `meta` before writing the reused row and add the new row's
/// full delta to `settled_sum` (Phase 1 already removed the old folded delta).
///
/// # Errors
///
/// Returns [`ActivityArithmeticError`] if reversing the folded delta or count overflows or
/// underflows; `meta` is left unchanged on error.
pub fn unpend_key(
    meta: &mut ActivityMeta,
    id: &ActivityId,
) -> Result<bool, ActivityArithmeticError> {
    let Some(&folded_delta) = meta.pending_delete.get(id) else {
        return Ok(false);
    };
    let next_balance = checked_sub_signed(
        meta.checkpoint_balance,
        folded_delta,
        ArithmeticOp::CheckpointBalanceSub,
    )?;
    let next_count =
        meta.checkpoint_count
            .checked_sub(1)
            .ok_or(ActivityArithmeticError::CountUnderflow {
                count: meta.checkpoint_count,
            })?;
    meta.pending_delete.remove(id);
    meta.checkpoint_balance = next_balance;
    meta.checkpoint_count = next_count;
    Ok(true)
}

/// Returns whether a [`PendingPart`] holds settled-snapshot reconciliation open.
pub const fn is_blocking_pending_part<Tx, Ch, Ph>(part: &PendingPart<Tx, Ch, Ph>) -> bool {
    match part {
        PendingPart::BelowDust { .. }
        | PendingPart::BelowFee { .. }
        | PendingPart::FeeOverLimit { .. }
        | PendingPart::FeeOverShare { .. }
        | PendingPart::NoChannel { .. }
        | PendingPart::Unconfirmed { .. }
        | PendingPart::Waiting { .. } => false,
        PendingPart::Closing { .. }
        | PendingPart::IncomingPayment { .. }
        | PendingPart::Outgoing { .. }
        | PendingPart::Splicing { .. } => true,
    }
}

/// Conditions required before settled-snapshot reconciliation or baseline capture runs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "one flag per settled-snapshot gate condition"
)]
pub struct SettledSnapshotGate {
    pub index_ready: bool,
    pub lightning_synced_after_start: bool,
    pub onchain_synced_after_start: bool,
    pub balance_uncounted: bool,
    pub has_blocking_pending_part: bool,
    pub has_pending_outbound_htlcs: bool,
    pub has_negotiating_onchain_send: bool,
    pub unpriced_present: bool,
    pub corrupt_rows_present: bool,
}

impl SettledSnapshotGate {
    pub const fn is_settled(self) -> bool {
        self.index_ready
            && self.lightning_synced_after_start
            && self.onchain_synced_after_start
            && !self.balance_uncounted
            && !self.has_blocking_pending_part
            && !self.has_pending_outbound_htlcs
            && !self.has_negotiating_onchain_send
            && !self.unpriced_present
            && !self.corrupt_rows_present
    }
}

/// Sums net deltas of entries not in `pending_delete`.
///
/// # Errors
///
/// Returns [`EntriesSumError::UnknownDelta`] on the first entry whose net delta is
/// [`Priced::Unknown`], or [`EntriesSumError::Arithmetic`] on signed `i128` overflow.
pub fn entries_net_delta_sum<'a>(
    entries: impl IntoIterator<Item = &'a ActivityEntry>,
    pending_delete: &BTreeMap<ActivityId, SignedMsat>,
) -> Result<SignedMsat, EntriesSumError> {
    entries
        .into_iter()
        .filter(|entry| !pending_delete.contains_key(&entry.id()))
        .try_fold(SignedMsat::ZERO, |sum, entry| match entry.net_delta()? {
            Priced::Known(delta) => {
                checked_add_signed(sum, delta, ArithmeticOp::EntriesDeltaSum).map_err(Into::into)
            }
            Priced::Unknown => Err(EntriesSumError::UnknownDelta { id: entry.id() }),
        })
}

/// Computes `settled_balance - (opening_balance + checkpoint_balance + entries_sum)`.
///
/// # Errors
///
/// Returns [`ActivityArithmeticError::SignedOverflow`] if any addition or subtraction overflows.
pub const fn accounting_residual(
    settled_balance: Msat,
    meta: &ActivityMeta,
    entries_sum: SignedMsat,
) -> Result<Option<SignedMsat>, ActivityArithmeticError> {
    let Some(opening) = meta.opening_balance else {
        return Ok(None);
    };
    let with_checkpoint =
        match checked_add_signed(opening, meta.checkpoint_balance, ArithmeticOp::AccountedSum) {
            Ok(value) => value,
            Err(err) => return Err(err),
        };
    let accounted =
        match checked_add_signed(with_checkpoint, entries_sum, ArithmeticOp::AccountedSum) {
            Ok(value) => value,
            Err(err) => return Err(err),
        };
    match checked_sub_signed(
        SignedMsat(settled_balance.0 as i128),
        accounted,
        ArithmeticOp::AccountingResidual,
    ) {
        Ok(value) => Ok(Some(value)),
        Err(err) => Err(err),
    }
}

/// Whether a new `Unattributed` residual can be appended or must coalesce into the newest entry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UnattributedBudget {
    AtCap { newest: UnattributedId },
    UnderCap { next: UnattributedId },
}

impl UnattributedBudget {
    pub const fn from_state(
        count: usize,
        newest: Option<UnattributedId>,
        next: UnattributedId,
    ) -> Self {
        match (count >= MAX_UNATTRIBUTED_ENTRIES, newest) {
            (true, Some(newest)) => Self::AtCap { newest },
            _ => Self::UnderCap { next },
        }
    }
}

/// Inputs to pure settled-snapshot reconciliation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReconcileInput<'a> {
    pub meta: &'a ActivityMeta,
    pub settled_balance: Msat,
    pub entries_sum: SignedMsat,
    pub corrupt_rows_present: bool,
    pub unpriced_present: bool,
    pub unattributed: UnattributedBudget,
    pub now_secs: u64,
}

/// Why reconciliation suspended without setting a baseline or emitting `Unattributed`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReconcileSuspendReason {
    CorruptRows,
    UnpricedEntries,
}

/// Pure result of reconciling a settled snapshot against persisted accounting state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReconcileOutcome {
    Balanced,
    CoalesceUnattributed {
        id: UnattributedId,
        delta_adjustment: SignedMsat,
    },
    EmitUnattributed(ActivityEntry),
    SetOpeningBalance {
        opening_balance: SignedMsat,
    },
    Suspended {
        reason: ReconcileSuspendReason,
    },
}

/// Reconciles `settled_balance` against `opening_balance + checkpoint_balance + entries_sum`.
///
/// # Errors
///
/// Returns [`ActivityArithmeticError::SignedOverflow`] if computing the baseline or residual
/// overflows `i128`.
pub fn reconcile_settled(
    input: &ReconcileInput<'_>,
) -> Result<ReconcileOutcome, ActivityArithmeticError> {
    if input.corrupt_rows_present {
        return Ok(ReconcileOutcome::Suspended {
            reason: ReconcileSuspendReason::CorruptRows,
        });
    }
    if input.unpriced_present {
        return Ok(ReconcileOutcome::Suspended {
            reason: ReconcileSuspendReason::UnpricedEntries,
        });
    }
    let Some(residual) = accounting_residual(input.settled_balance, input.meta, input.entries_sum)?
    else {
        let after_checkpoint = checked_sub_signed(
            SignedMsat::from(input.settled_balance),
            input.meta.checkpoint_balance,
            ArithmeticOp::OpeningBalance,
        )?;
        let opening_balance = checked_sub_signed(
            after_checkpoint,
            input.entries_sum,
            ArithmeticOp::OpeningBalance,
        )?;
        return Ok(ReconcileOutcome::SetOpeningBalance { opening_balance });
    };
    if residual == SignedMsat::ZERO {
        return Ok(ReconcileOutcome::Balanced);
    }
    Ok(match input.unattributed {
        UnattributedBudget::AtCap { newest } => ReconcileOutcome::CoalesceUnattributed {
            id: newest,
            delta_adjustment: residual,
        },
        UnattributedBudget::UnderCap { next } => {
            ReconcileOutcome::EmitUnattributed(ActivityEntry {
                created_at_secs: input.now_secs,
                finalized: true,
                kind: ActivityKind::Unattributed {
                    delta: residual,
                    episode: next,
                },
            })
        }
    })
}

/// Candidate opening baseline or drift observed on a prior settled sync cycle.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PendingCandidate {
    pub value: SignedMsat,
    pub first_seen_lightning_secs: u64,
    pub first_seen_onchain_secs: u64,
}

/// Whether a reconciliation candidate has held across two consecutive sync cycles.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConfirmStatus {
    Confirmed(SignedMsat),
    Pending(PendingCandidate),
}

/// Requires the exact same `value` across two sync cycles with strictly newer timestamps.
///
/// Callers must clear any stored candidate when reconciliation returns
/// [`ReconcileOutcome::Balanced`].
pub fn confirm_across_syncs(
    previous: Option<PendingCandidate>,
    value: SignedMsat,
    lightning_synced_secs: u64,
    onchain_synced_secs: u64,
) -> ConfirmStatus {
    if let Some(prev) = previous
        && prev.value == value
        && lightning_synced_secs > prev.first_seen_lightning_secs
        && onchain_synced_secs > prev.first_seen_onchain_secs
    {
        ConfirmStatus::Confirmed(value)
    } else if let Some(prev) = previous
        && prev.value == value
    {
        ConfirmStatus::Pending(prev)
    } else {
        ConfirmStatus::Pending(PendingCandidate {
            value,
            first_seen_lightning_secs: lightning_synced_secs,
            first_seen_onchain_secs: onchain_synced_secs,
        })
    }
}

/// Pure plan for crash-safe activity checkpointing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CheckpointPlan {
    NoOp,
    Prune {
        folded_ids: Vec<ActivityId>,
        folded_delta: SignedMsat,
        phase2_meta: ActivityMeta,
    },
    ResumeDelete {
        pending_delete: BTreeMap<ActivityId, SignedMsat>,
        cleared_meta: ActivityMeta,
    },
}

/// Plans one crash-safe checkpoint batch without ever folding `Pending` entries.
///
/// # Errors
///
/// Returns [`ActivityArithmeticError`] if pricing a candidate entry or updating checkpoint sums
/// or counts overflows.
pub fn plan_checkpoint(
    meta: &ActivityMeta,
    max_entries: MaxActivityEntries,
    entries_oldest_first: &[ActivityEntry],
    now_secs: u64,
) -> Result<CheckpointPlan, ActivityArithmeticError> {
    if !meta.pending_delete.is_empty() {
        return Ok(CheckpointPlan::ResumeDelete {
            pending_delete: meta.pending_delete.clone(),
            cleared_meta: ActivityMeta {
                pending_delete: BTreeMap::new(),
                updated_at_secs: now_secs,
                ..meta.clone()
            },
        });
    }
    if entries_oldest_first.len() <= max_entries.get() {
        return Ok(CheckpointPlan::NoOp);
    }

    let mut seen = BTreeSet::new();
    let mut folded_ids = Vec::with_capacity(PRUNE_BATCH);
    let mut folded_delta = SignedMsat::ZERO;
    for entry in entries_oldest_first {
        if folded_ids.len() >= PRUNE_BATCH {
            break;
        }
        let id = entry.id();
        if !entry.is_foldable() || !seen.insert(id) {
            continue;
        }
        let Priced::Known(delta) = entry.net_delta()? else {
            continue;
        };
        folded_delta = checked_add_signed(folded_delta, delta, ArithmeticOp::FoldedBatchDelta)?;
        folded_ids.push(id);
    }

    if folded_ids.is_empty() {
        return Ok(CheckpointPlan::NoOp);
    }
    let checkpoint_balance = checked_add_signed(
        meta.checkpoint_balance,
        folded_delta,
        ArithmeticOp::CheckpointBalanceAdd,
    )?;
    let added =
        u64::try_from(folded_ids.len()).map_err(|_| ActivityArithmeticError::CountOverflow {
            added: u64::MAX,
            count: meta.checkpoint_count,
        })?;
    let checkpoint_count =
        meta.checkpoint_count
            .checked_add(added)
            .ok_or(ActivityArithmeticError::CountOverflow {
                added,
                count: meta.checkpoint_count,
            })?;
    let phase2_meta = ActivityMeta {
        opening_balance: meta.opening_balance,
        checkpoint_balance,
        checkpoint_count,
        updated_at_secs: now_secs,
        pending_delete: BTreeMap::new(),
    };
    Ok(CheckpointPlan::Prune {
        folded_ids,
        folded_delta,
        phase2_meta,
    })
}

/// Immediately removes `folded_delta` from the in-memory `settled_sum` once a checkpoint commits.
///
/// # Errors
///
/// Returns [`ActivityArithmeticError::SignedOverflow`] if `settled_sum - folded_delta` overflows.
pub const fn apply_checkpoint_phase1_to_settled_sum(
    settled_sum: SignedMsat,
    folded_delta: SignedMsat,
) -> Result<SignedMsat, ActivityArithmeticError> {
    checked_sub_signed(settled_sum, folded_delta, ArithmeticOp::Phase1SettledSumSub)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::closing::Unlocks;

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

    fn send_id(byte: u8) -> OnchainSendId {
        OnchainSendId([byte; 32])
    }

    fn outpoint(byte: u8, vout: u32) -> OutPoint {
        OutPoint {
            txid: txid(byte),
            vout,
        }
    }

    fn legacy_phase1_meta(
        phase2_meta: &ActivityMeta,
        folded_ids: &[ActivityId],
        entries: &[ActivityEntry],
    ) -> ActivityMeta {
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
        ActivityMeta {
            pending_delete,
            ..phase2_meta.clone()
        }
    }

    fn lr_entry(id_byte: u8, amount_msat: u64, created_at_secs: u64) -> ActivityEntry {
        ActivityEntry {
            created_at_secs,
            finalized: true,
            kind: ActivityKind::LnReceive {
                amount: Msat(amount_msat),
                fee: Msat(0),
                payment_hash: payment_hash(id_byte),
                payment_id: payment_id(id_byte),
            },
        }
    }

    fn ls_entry(
        id_byte: u8,
        amount_msat: u64,
        fee: Option<u64>,
        status: LnSendActivityStatus,
        finalized: bool,
    ) -> ActivityEntry {
        ActivityEntry {
            created_at_secs: u64::from(id_byte),
            finalized,
            kind: ActivityKind::LnSend {
                amount: Msat(amount_msat),
                failure: None,
                fee: fee.map(Msat),
                payment_hash: Some(payment_hash(id_byte)),
                payment_id: payment_id(id_byte),
                status,
            },
        }
    }

    fn unique_id(seq: u64) -> PaymentId {
        let mut bytes = [0_u8; 32];
        bytes[..8].copy_from_slice(&seq.to_be_bytes());
        PaymentId(bytes)
    }

    fn settled_lr(seq: u64, amount_msat: u64) -> ActivityEntry {
        let id = unique_id(seq);
        ActivityEntry {
            created_at_secs: seq,
            finalized: true,
            kind: ActivityKind::LnReceive {
                amount: Msat(amount_msat),
                fee: Msat(0),
                payment_hash: PaymentHash(id.0),
                payment_id: id,
            },
        }
    }

    #[test]
    fn max_activity_entries_enforces_minimum_and_default() {
        assert_eq!(MaxActivityEntries::default().get(), 10_000);
        assert_eq!(MaxActivityEntries::default().to_string(), "10000 entries");
        for low in [0, 1, 49] {
            assert_eq!(
                MaxActivityEntries::new(low),
                Err(MaxActivityEntriesTooLow { entries: low }),
                "{low}"
            );
        }
        for valid in [50, 500, 10_000, usize::MAX] {
            let cap = MaxActivityEntries::new(valid).unwrap();
            assert_eq!(cap.get(), valid);
            assert_eq!(cap.get(), valid);
        }
    }

    #[test]
    fn activity_id_round_trips_all_eight_prefixes_and_stays_in_kv_alphabet() {
        let ids = [
            ActivityId::AnchorBump(txid(0x11)),
            ActivityId::ChannelClose(channel_id(0x22)),
            ActivityId::LnReceive(payment_id(0x33)),
            ActivityId::LnSend(payment_id(0x44)),
            ActivityId::OnchainDeposit(payment_id(0x55)),
            ActivityId::OnchainSend(send_id(0x66)),
            ActivityId::SpliceIn(UserSpliceId(0x0123_4567_89ab_cdef_fedc_ba98_7654_3210)),
            ActivityId::Unattributed(UnattributedId(0x0123_4567_89ab_cdef)),
        ];
        let prefixes = ["ab", "cc", "lr", "ls", "od", "os", "si", "un"];
        for (id, prefix) in ids.into_iter().zip(prefixes) {
            let key = id.to_string();
            assert_eq!(id.prefix(), prefix);
            assert!(key.starts_with(&format!("{prefix}_")));
            assert!(key.len() <= 128);
            assert!(
                key.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
            );
            assert_eq!(key.parse::<ActivityId>(), Ok(id));
        }
        let ordered_txid = Txid::from_byte_array({
            let mut bytes = [0_u8; 32];
            bytes[0] = 0xaa;
            bytes[31] = 0xbb;
            bytes
        });
        let key = ActivityId::AnchorBump(ordered_txid).to_string();
        assert_eq!(
            key.parse::<ActivityId>(),
            Ok(ActivityId::AnchorBump(ordered_txid))
        );
    }

    #[test]
    fn activity_id_rejects_malformed_keys() {
        assert_eq!(
            "abc123".parse::<ActivityId>(),
            Err(ActivityIdError::MissingPrefix {
                key: "abc123".to_string()
            })
        );
        assert_eq!(
            "ua_0000000000000001".parse::<ActivityId>(),
            Err(ActivityIdError::UnknownPrefix {
                key: "ua_0000000000000001".to_string(),
                prefix: "ua".to_string(),
            })
        );
        assert_eq!(
            "lr_abcd".parse::<ActivityId>(),
            Err(ActivityIdError::WrongHexLength {
                expected: 64,
                found: 4,
                key: "lr_abcd".to_string(),
            })
        );
        let upper = format!("ab_{}", "AA".repeat(32));
        assert_eq!(
            upper.parse::<ActivityId>(),
            Err(ActivityIdError::InvalidHex {
                byte: b'A',
                key: upper,
                offset: 0,
            })
        );
        let bad_char = format!("un_{}z", "0".repeat(15));
        assert_eq!(
            bad_char.parse::<ActivityId>(),
            Err(ActivityIdError::InvalidHex {
                byte: b'z',
                key: bad_char,
                offset: 15,
            })
        );
    }

    #[test]
    fn send_failure_round_trips_all_ldk_reasons_and_rejects_unknown_codes() {
        let reasons = [
            (None, SendFailure::Unknown, "unknown"),
            (
                Some(PaymentFailureReason::BlindedPathCreationFailed),
                SendFailure::BlindedPathCreationFailed,
                "blinded_path_creation_failed",
            ),
            (
                Some(PaymentFailureReason::InvoiceRequestExpired),
                SendFailure::InvoiceRequestExpired,
                "invoice_request_expired",
            ),
            (
                Some(PaymentFailureReason::InvoiceRequestRejected),
                SendFailure::InvoiceRequestRejected,
                "invoice_request_rejected",
            ),
            (
                Some(PaymentFailureReason::PaymentExpired),
                SendFailure::PaymentExpired,
                "payment_expired",
            ),
            (
                Some(PaymentFailureReason::RecipientRejected),
                SendFailure::RecipientRejected,
                "recipient_rejected",
            ),
            (
                Some(PaymentFailureReason::RetriesExhausted),
                SendFailure::RetriesExhausted,
                "retries_exhausted",
            ),
            (
                Some(PaymentFailureReason::RouteNotFound),
                SendFailure::RouteNotFound,
                "route_not_found",
            ),
            (
                Some(PaymentFailureReason::UnexpectedError),
                SendFailure::UnexpectedError,
                "unexpected_error",
            ),
            (
                Some(PaymentFailureReason::UnknownRequiredFeatures),
                SendFailure::UnknownRequiredFeatures,
                "unknown_required_features",
            ),
            (
                Some(PaymentFailureReason::UserAbandoned),
                SendFailure::UserAbandoned,
                "user_abandoned",
            ),
        ];
        for (raw, expected, code) in reasons {
            let mapped = SendFailure::from(raw);
            assert_eq!(mapped, expected);
            assert_eq!(mapped.code(), code);
            assert_eq!(mapped.to_string(), code);
            assert_eq!(code.parse::<SendFailure>(), Ok(expected));
        }
        assert_eq!(
            "lsp_overcharged".parse::<SendFailure>(),
            Err(NotSendFailure("lsp_overcharged".to_string()))
        );
    }

    #[test]
    fn net_delta_matches_lightning_and_deposit_rules() {
        assert_eq!(
            lr_entry(1, 50_000, 1).net_delta(),
            Ok(Priced::Known(SignedMsat(50_000)))
        );
        assert_eq!(
            ls_entry(1, 10_000, Some(250), LnSendActivityStatus::Settled, true).net_delta(),
            Ok(Priced::Known(SignedMsat(-10_250)))
        );
        assert_eq!(
            ls_entry(1, 10_000, None, LnSendActivityStatus::Settled, false).net_delta(),
            Ok(Priced::Unknown)
        );
        assert_eq!(
            ls_entry(1, 10_000, None, LnSendActivityStatus::Settled, true).net_delta(),
            Ok(Priced::Known(SignedMsat::ZERO))
        );
        assert_eq!(
            ls_entry(1, 10_000, Some(250), LnSendActivityStatus::Pending, false).net_delta(),
            Ok(Priced::Known(SignedMsat::ZERO))
        );
        assert_eq!(
            ls_entry(1, 10_000, None, LnSendActivityStatus::Failed, false).net_delta(),
            Ok(Priced::Known(SignedMsat::ZERO))
        );

        let deposit = |in_balance, status| ActivityKind::OnchainDeposit {
            amount: Msat(25_000),
            confirmations: 0,
            in_balance,
            payment_id: payment_id(2),
            status,
            txid: txid(2),
        };
        assert_eq!(
            deposit(false, OnchainActivityStatus::Confirmed).net_delta(true),
            Ok(Priced::Known(SignedMsat(25_000)))
        );
        assert_eq!(
            deposit(true, OnchainActivityStatus::Unconfirmed).net_delta(false),
            Ok(Priced::Known(SignedMsat(25_000)))
        );
        assert_eq!(
            deposit(false, OnchainActivityStatus::Unconfirmed).net_delta(false),
            Ok(Priced::Known(SignedMsat::ZERO))
        );
        assert_eq!(
            deposit(true, OnchainActivityStatus::Conflicted).net_delta(true),
            Ok(Priced::Known(SignedMsat::ZERO))
        );

        assert_eq!(
            ActivityKind::Unattributed {
                delta: SignedMsat(-123),
                episode: UnattributedId(1),
            }
            .net_delta(true),
            Ok(Priced::Known(SignedMsat(-123)))
        );
    }

    #[test]
    fn net_delta_matches_anchor_and_splice_rules() {
        assert_eq!(anchor_bump_fee(Sat(500), Sat(200)), Some(Msat(300_000)));
        assert_eq!(anchor_bump_fee(Sat(200), Sat(500)), None);
        let bump = |fee, is_canonical, status| ActivityKind::AnchorBump {
            channel_id: Some(channel_id(3)),
            confirmations: 0,
            fee,
            is_canonical,
            status,
            txid: txid(3),
        };
        assert_eq!(
            bump(Some(Msat(300_000)), false, OnchainActivityStatus::Confirmed).net_delta(true),
            Ok(Priced::Known(SignedMsat(-300_000)))
        );
        assert_eq!(
            bump(
                Some(Msat(300_000)),
                true,
                OnchainActivityStatus::Unconfirmed
            )
            .net_delta(false),
            Ok(Priced::Known(SignedMsat(-300_000)))
        );
        assert_eq!(
            bump(
                Some(Msat(300_000)),
                false,
                OnchainActivityStatus::Unconfirmed
            )
            .net_delta(false),
            Ok(Priced::Known(SignedMsat::ZERO))
        );
        assert_eq!(
            bump(Some(Msat(300_000)), true, OnchainActivityStatus::Conflicted).net_delta(true),
            Ok(Priced::Known(SignedMsat::ZERO))
        );
        assert_eq!(
            bump(None, true, OnchainActivityStatus::Confirmed).net_delta(false),
            Ok(Priced::Unknown)
        );
        assert_eq!(
            bump(None, true, OnchainActivityStatus::Confirmed).net_delta(true),
            Ok(Priced::Known(SignedMsat::ZERO))
        );

        let splice = |status| ActivityKind::SpliceIn {
            added: Msat(50_000_000),
            confirmations: 0,
            fee: Msat(400_000),
            status,
            txid: Some(txid(5)),
            user_splice_id: UserSpliceId(5),
        };
        assert_eq!(
            splice(SpliceInActivityStatus::Unconfirmed).net_delta(false),
            Ok(Priced::Known(SignedMsat(-400_000)))
        );
        assert_eq!(
            splice(SpliceInActivityStatus::Confirmed).net_delta(true),
            Ok(Priced::Known(SignedMsat(-400_000)))
        );
        assert_eq!(
            splice(SpliceInActivityStatus::Failed).net_delta(true),
            Ok(Priced::Known(SignedMsat::ZERO))
        );
        assert_eq!(
            splice(SpliceInActivityStatus::Conflicted).net_delta(true),
            Ok(Priced::Known(SignedMsat::ZERO))
        );
    }

    #[test]
    fn net_delta_matches_onchain_send_rules() {
        let direct_ret = direct_send_returned_to_wallet(
            Msat(10_000_000),
            Msat(500_000),
            Sat(20_000),
            Sat(19_500),
        );
        assert_eq!(direct_ret, Msat(10_000_000));
        assert_eq!(splice_out_returned_to_wallet(Sat(10_000)), Msat(10_000_000));

        let onchain_send = |amount, fee, confirmations, is_canonical, returned, status| {
            ActivityKind::OnchainSend {
                address: "bcrt1qtest".to_string(),
                amount,
                confirmations,
                fee,
                id: send_id(4),
                is_canonical,
                returned_to_wallet: returned,
                status,
                txid: Some(txid(4)),
            }
        };
        assert_eq!(
            onchain_send(
                Some(Msat(10_000_000)),
                Some(Msat(500_000)),
                1,
                true,
                direct_ret,
                OnchainSendActivityStatus::Confirmed,
            )
            .net_delta(false),
            Ok(Priced::Known(SignedMsat(-500_000)))
        );
        assert_eq!(
            onchain_send(
                Some(Msat(10_000_000)),
                Some(Msat(500_000)),
                0,
                false,
                Msat(0),
                OnchainSendActivityStatus::Confirming,
            )
            .net_delta(false),
            Ok(Priced::Known(SignedMsat::ZERO))
        );
        assert_eq!(
            onchain_send(
                Some(Msat(10_000_000)),
                None,
                5,
                true,
                Msat(0),
                OnchainSendActivityStatus::Confirmed,
            )
            .net_delta(false),
            Ok(Priced::Unknown)
        );
        assert_eq!(
            onchain_send(
                Some(Msat(10_000_000)),
                None,
                FINALIZATION_DEPTH,
                true,
                Msat(0),
                OnchainSendActivityStatus::Confirmed,
            )
            .net_delta(false),
            Ok(Priced::Known(SignedMsat::ZERO))
        );
        for inactive in [
            OnchainSendActivityStatus::Conflicted,
            OnchainSendActivityStatus::Failed,
            OnchainSendActivityStatus::Negotiating,
        ] {
            assert_eq!(
                onchain_send(
                    Some(Msat(10_000_000)),
                    Some(Msat(500_000)),
                    0,
                    true,
                    Msat(0),
                    inactive,
                )
                .net_delta(false),
                Ok(Priced::Known(SignedMsat::ZERO))
            );
        }
    }

    #[test]
    fn channel_close_restricts_balance_and_loss_to_settled_cooperative_closes() {
        let coop = channel_close_outcome(
            ClosingType::Cooperative {
                channel_balance: Some(Msat(100_000)),
            },
            SignedMsat(97_000),
            Some(Msat(2_000)),
            CloseActivityStatus::Settled,
            true,
        )
        .unwrap();
        assert_eq!(coop.channel_balance, Some(Msat(100_000)));
        assert_eq!(coop.close_loss, Some(SignedMsat(1_000)));
        assert_eq!(coop.net_delta, Priced::Known(SignedMsat(-3_000)));

        for force in [
            ClosingType::LocalForce,
            ClosingType::Other,
            ClosingType::RemoteForce,
            ClosingType::Revoked,
        ] {
            let unfinalized = channel_close_outcome(
                force,
                SignedMsat(0),
                None,
                CloseActivityStatus::Settled,
                false,
            )
            .unwrap();
            assert_eq!(unfinalized.channel_balance, None);
            assert_eq!(unfinalized.close_loss, None);
            assert_eq!(unfinalized.net_delta, Priced::Unknown);

            let finalized = channel_close_outcome(
                force,
                SignedMsat(0),
                None,
                CloseActivityStatus::Settled,
                true,
            )
            .unwrap();
            assert_eq!(finalized.net_delta, Priced::Known(SignedMsat::ZERO));

            let with_fee = channel_close_outcome(
                force,
                SignedMsat(80_000),
                Some(Msat(1_500)),
                CloseActivityStatus::Settled,
                true,
            )
            .unwrap();
            assert_eq!(with_fee.close_loss, None);
            assert_eq!(with_fee.net_delta, Priced::Known(SignedMsat(-1_500)));
        }

        let closing = ActivityKind::ChannelClose {
            channel_id: channel_id(9),
            claimed: SignedMsat(0),
            closing_type: ClosingType::Cooperative {
                channel_balance: Some(Msat(100_000)),
            },
            fee: Some(Msat(0)),
            funding_txo: Some(outpoint(9, 0)),
            status: CloseActivityStatus::Closing,
            unlock_height: Some(144),
        };
        assert_eq!(
            closing.net_delta(false),
            Ok(Priced::Known(SignedMsat::ZERO))
        );
        assert_eq!(closing.close_loss(), Ok(None));

        let adj = settled_delta_adjustment(SignedMsat(-10_000), SignedMsat(-3_000)).unwrap();
        assert_eq!(adj, SignedMsat(7_000));
        assert_eq!(SignedMsat(-10_000).0 + adj.0, -3_000);
    }

    #[test]
    fn batch_sweep_split_handles_duplicates_ties_and_zero_inputs() {
        assert_eq!(split_batch_sweep_fee(&[], Sat(100)), Vec::new());

        let dup = split_batch_sweep_fee(
            &[
                BatchSweepInput {
                    channel_id: channel_id(2),
                    amount: Sat(100),
                },
                BatchSweepInput {
                    channel_id: channel_id(1),
                    amount: Sat(50),
                },
                BatchSweepInput {
                    channel_id: channel_id(1),
                    amount: Sat(50),
                },
            ],
            Sat(3),
        );
        assert_eq!(dup.len(), 2);
        assert_eq!(dup[0].channel_id, channel_id(1));
        assert_eq!(dup[0].fee, Sat(2));
        assert_eq!(dup[0].claimed, SignedMsat(98_000));
        assert_eq!(dup[1].channel_id, channel_id(2));
        assert_eq!(dup[1].fee, Sat(1));
        assert_eq!(dup[1].claimed, SignedMsat(99_000));

        let zero = split_batch_sweep_fee(
            &[
                BatchSweepInput {
                    channel_id: channel_id(3),
                    amount: Sat(0),
                },
                BatchSweepInput {
                    channel_id: channel_id(1),
                    amount: Sat(0),
                },
            ],
            Sat(3),
        );
        assert_eq!(zero[0].fee, Sat(2));
        assert_eq!(zero[1].fee, Sat(1));
    }

    #[test]
    fn settled_snapshot_gate_and_blocking_pending_parts() {
        let settled = SettledSnapshotGate {
            index_ready: true,
            lightning_synced_after_start: true,
            onchain_synced_after_start: true,
            balance_uncounted: false,
            has_blocking_pending_part: false,
            has_pending_outbound_htlcs: false,
            has_negotiating_onchain_send: false,
            unpriced_present: false,
            corrupt_rows_present: false,
        };
        assert!(settled.is_settled());
        assert!(
            !SettledSnapshotGate {
                index_ready: false,
                ..settled
            }
            .is_settled()
        );
        assert!(
            !SettledSnapshotGate {
                lightning_synced_after_start: false,
                ..settled
            }
            .is_settled()
        );
        assert!(
            !SettledSnapshotGate {
                onchain_synced_after_start: false,
                ..settled
            }
            .is_settled()
        );
        assert!(
            !SettledSnapshotGate {
                balance_uncounted: true,
                ..settled
            }
            .is_settled()
        );
        assert!(
            !SettledSnapshotGate {
                has_blocking_pending_part: true,
                ..settled
            }
            .is_settled()
        );
        assert!(
            !SettledSnapshotGate {
                has_pending_outbound_htlcs: true,
                ..settled
            }
            .is_settled()
        );
        assert!(
            !SettledSnapshotGate {
                has_negotiating_onchain_send: true,
                ..settled
            }
            .is_settled()
        );
        assert!(
            !SettledSnapshotGate {
                unpriced_present: true,
                ..settled
            }
            .is_settled()
        );
        assert!(
            !SettledSnapshotGate {
                corrupt_rows_present: true,
                ..settled
            }
            .is_settled()
        );

        assert!(is_blocking_pending_part(&PendingPart::<u8>::Closing {
            amount: Msat(1),
            channel: 1,
            unlocks: Unlocks::Released { held: None },
        }));
        assert!(is_blocking_pending_part(
            &PendingPart::<u8>::IncomingPayment { amount: Msat(1) }
        ));
        assert!(is_blocking_pending_part(&PendingPart::<u8>::Outgoing {
            amount: Msat(1),
            payment_hash: 1,
            timeout_height: 100,
        }));
        assert!(is_blocking_pending_part(&PendingPart::<u8>::Splicing {
            amount: Msat(1),
            signed: None,
        }));
        assert!(!is_blocking_pending_part(&PendingPart::<u8>::Waiting {
            amount: Msat(1)
        }));
        assert!(!is_blocking_pending_part(&PendingPart::<u8>::Unconfirmed {
            amount: Msat(1),
            txid: 1,
        }));
    }

    #[test]
    fn activity_meta_summary_is_visible_with_baseline_or_folded_entries() {
        let empty = ActivityMeta::default();
        assert_eq!(empty.summary(), None);

        let folded_only = ActivityMeta {
            opening_balance: None,
            checkpoint_balance: SignedMsat(2_000),
            checkpoint_count: 50,
            updated_at_secs: 7,
            pending_delete: BTreeMap::new(),
        };
        assert_eq!(
            folded_only.summary(),
            Some(CheckpointSummary {
                opening_balance: None,
                checkpoint_balance: SignedMsat(2_000),
                checkpoint_count: 50,
                updated_at_secs: 7,
            })
        );

        let zero_baseline = ActivityMeta {
            opening_balance: Some(SignedMsat::ZERO),
            checkpoint_balance: SignedMsat::ZERO,
            checkpoint_count: 0,
            updated_at_secs: 9,
            pending_delete: BTreeMap::new(),
        };
        assert_eq!(
            zero_baseline.summary(),
            Some(CheckpointSummary {
                opening_balance: Some(SignedMsat::ZERO),
                checkpoint_balance: SignedMsat::ZERO,
                checkpoint_count: 0,
                updated_at_secs: 9,
            })
        );
    }

    #[test]
    fn reconcile_upgrade_baseline_corrupt_suspension_and_coalescing() {
        let upgrade_meta = ActivityMeta {
            opening_balance: None,
            checkpoint_balance: SignedMsat(20_000),
            checkpoint_count: 50,
            updated_at_secs: 1,
            pending_delete: BTreeMap::new(),
        };
        let baseline = reconcile_settled(&ReconcileInput {
            meta: &upgrade_meta,
            settled_balance: Msat(100_000),
            entries_sum: SignedMsat(30_000),
            corrupt_rows_present: false,
            unpriced_present: false,
            unattributed: UnattributedBudget::from_state(0, None, UnattributedId(1)),
            now_secs: 10,
        })
        .unwrap();
        assert_eq!(
            baseline,
            ReconcileOutcome::SetOpeningBalance {
                opening_balance: SignedMsat(50_000),
            }
        );

        let suspended = reconcile_settled(&ReconcileInput {
            meta: &ActivityMeta {
                opening_balance: Some(SignedMsat(50_000)),
                ..upgrade_meta.clone()
            },
            settled_balance: Msat(101_000),
            entries_sum: SignedMsat(30_000),
            corrupt_rows_present: true,
            unpriced_present: false,
            unattributed: UnattributedBudget::from_state(0, None, UnattributedId(1)),
            now_secs: 10,
        })
        .unwrap();
        assert_eq!(
            suspended,
            ReconcileOutcome::Suspended {
                reason: ReconcileSuspendReason::CorruptRows,
            }
        );

        let unpriced = reconcile_settled(&ReconcileInput {
            meta: &upgrade_meta,
            settled_balance: Msat(101_000),
            entries_sum: SignedMsat(30_000),
            corrupt_rows_present: false,
            unpriced_present: true,
            unattributed: UnattributedBudget::from_state(0, None, UnattributedId(1)),
            now_secs: 10,
        })
        .unwrap();
        assert_eq!(
            unpriced,
            ReconcileOutcome::Suspended {
                reason: ReconcileSuspendReason::UnpricedEntries,
            }
        );
    }

    #[test]
    fn reconcile_coalescing_at_cap_preserves_zero_residual() {
        let active_meta = ActivityMeta {
            opening_balance: Some(SignedMsat(50_000)),
            checkpoint_balance: SignedMsat(20_000),
            checkpoint_count: 50,
            updated_at_secs: 1,
            pending_delete: BTreeMap::new(),
        };
        let mut entries = vec![ActivityEntry {
            created_at_secs: 5,
            finalized: true,
            kind: ActivityKind::Unattributed {
                delta: SignedMsat(30_000),
                episode: UnattributedId(32),
            },
        }];
        let before_sum = entries_net_delta_sum(&entries, &active_meta.pending_delete).unwrap();
        let coalesced = reconcile_settled(&ReconcileInput {
            meta: &active_meta,
            settled_balance: Msat(99_500),
            entries_sum: before_sum,
            corrupt_rows_present: false,
            unpriced_present: false,
            unattributed: UnattributedBudget::from_state(
                MAX_UNATTRIBUTED_ENTRIES,
                Some(UnattributedId(32)),
                UnattributedId(33),
            ),
            now_secs: 20,
        })
        .unwrap();
        assert_eq!(
            coalesced,
            ReconcileOutcome::CoalesceUnattributed {
                id: UnattributedId(32),
                delta_adjustment: SignedMsat(-500),
            }
        );
        if let ReconcileOutcome::CoalesceUnattributed {
            id,
            delta_adjustment,
        } = coalesced
        {
            let target = entries
                .iter_mut()
                .find(|entry| entry.id() == ActivityId::Unattributed(id))
                .unwrap();
            let ActivityKind::Unattributed { delta, .. } = &mut target.kind else {
                panic!("expected Unattributed entry");
            };
            *delta = delta.checked_add(delta_adjustment).unwrap();
        }
        let after_sum = entries_net_delta_sum(&entries, &active_meta.pending_delete).unwrap();
        assert_eq!(
            accounting_residual(Msat(99_500), &active_meta, after_sum),
            Ok(Some(SignedMsat::ZERO))
        );
    }

    #[test]
    fn confirm_across_syncs_requires_matching_value_and_both_newer_timestamps() {
        let first = confirm_across_syncs(None, SignedMsat(-100), 10, 12);
        let ConfirmStatus::Pending(cand) = first else {
            panic!("first observation must stay pending");
        };
        assert_eq!(
            confirm_across_syncs(Some(cand), SignedMsat(-100), 10, 12),
            ConfirmStatus::Pending(cand)
        );
        assert_eq!(
            confirm_across_syncs(Some(cand), SignedMsat(-100), 11, 12),
            ConfirmStatus::Pending(cand)
        );
        assert_eq!(
            confirm_across_syncs(Some(cand), SignedMsat(-100), 10, 13),
            ConfirmStatus::Pending(cand)
        );
        assert_eq!(
            confirm_across_syncs(Some(cand), SignedMsat(-200), 11, 13),
            ConfirmStatus::Pending(PendingCandidate {
                value: SignedMsat(-200),
                first_seen_lightning_secs: 11,
                first_seen_onchain_secs: 13,
            })
        );
        assert_eq!(
            confirm_across_syncs(Some(cand), SignedMsat(-100), 11, 13),
            ConfirmStatus::Confirmed(SignedMsat(-100))
        );
    }

    #[test]
    fn plan_checkpoint_skips_pending_and_resumes_phase2_idempotently() {
        let cap = MaxActivityEntries::new(50).unwrap();
        let meta = ActivityMeta {
            opening_balance: Some(SignedMsat(0)),
            ..ActivityMeta::default()
        };

        let all_pending: Vec<_> = (0..51)
            .map(|i| ls_entry(i, 1_000, None, LnSendActivityStatus::Pending, false))
            .collect();
        assert_eq!(
            plan_checkpoint(&meta, cap, &all_pending, 100),
            Ok(CheckpointPlan::NoOp)
        );

        let mut mixed: Vec<_> = (0..50).map(|i| settled_lr(i, 1_000)).collect();
        mixed.insert(
            0,
            ls_entry(200, 5_000, None, LnSendActivityStatus::Pending, false),
        );
        mixed.push(ls_entry(
            201,
            2_000,
            None,
            LnSendActivityStatus::Failed,
            false,
        ));
        let plan = plan_checkpoint(&meta, cap, &mixed, 200).unwrap();
        let CheckpointPlan::Prune {
            folded_ids,
            folded_delta,
            phase2_meta,
        } = plan
        else {
            panic!("expected Prune plan");
        };
        let phase1_meta = legacy_phase1_meta(&phase2_meta, &folded_ids, &mixed);
        assert_eq!(folded_ids.len(), PRUNE_BATCH);
        assert!(!folded_ids.contains(&ActivityId::LnSend(payment_id(200))));
        assert_eq!(folded_delta, SignedMsat(50_000));
        assert_eq!(phase1_meta.checkpoint_balance, SignedMsat(50_000));
        assert_eq!(phase1_meta.checkpoint_count, 50);
        assert_eq!(phase1_meta.pending_delete.len(), 50);
        assert!(phase2_meta.pending_delete.is_empty());
        assert_eq!(
            phase1_meta.checkpoint_state(),
            CheckpointState::PendingDelete(&phase1_meta.pending_delete)
        );
        assert_eq!(phase2_meta.checkpoint_state(), CheckpointState::Idle);

        let resumed = plan_checkpoint(&phase1_meta, cap, &mixed, 205).unwrap();
        assert_eq!(
            resumed,
            CheckpointPlan::ResumeDelete {
                pending_delete: phase1_meta.pending_delete.clone(),
                cleared_meta: ActivityMeta {
                    updated_at_secs: 205,
                    ..phase2_meta
                },
            }
        );
        assert_eq!(
            apply_checkpoint_phase1_to_settled_sum(SignedMsat(50_000), folded_delta),
            Ok(SignedMsat::ZERO)
        );
    }

    #[test]
    fn unpend_key_preserves_reused_ls_and_cc_entries_across_phase1_crash() {
        let cap = MaxActivityEntries::new(50).unwrap();
        let retried_ls = ls_entry(7, 2_000, None, LnSendActivityStatus::Failed, false);
        let late_cc = ActivityEntry {
            created_at_secs: 8,
            finalized: true,
            kind: ActivityKind::ChannelClose {
                channel_id: channel_id(9),
                claimed: SignedMsat(90_000),
                closing_type: ClosingType::Cooperative {
                    channel_balance: Some(Msat(100_000)),
                },
                fee: Some(Msat(1_000)),
                funding_txo: Some(outpoint(9, 0)),
                status: CloseActivityStatus::Settled,
                unlock_height: None,
            },
        };
        let mut entries: Vec<_> = (0..49).map(|i| settled_lr(i + 10, 1_000)).collect();
        entries.insert(0, retried_ls.clone());
        entries.insert(1, late_cc.clone());

        let meta = ActivityMeta {
            opening_balance: Some(SignedMsat(100_000)),
            ..ActivityMeta::default()
        };
        let initial_sum = entries_net_delta_sum(&entries, &meta.pending_delete).unwrap();
        let settled_balance = Msat(u64::try_from(100_000 + initial_sum.0).unwrap());
        assert_eq!(
            accounting_residual(settled_balance, &meta, initial_sum),
            Ok(Some(SignedMsat::ZERO))
        );

        let CheckpointPlan::Prune {
            folded_ids,
            phase2_meta,
            ..
        } = plan_checkpoint(&meta, cap, &entries, 100).unwrap()
        else {
            panic!("expected Prune plan");
        };
        let mut phase1_meta = legacy_phase1_meta(&phase2_meta, &folded_ids, &entries);
        assert!(phase1_meta.pending_delete.contains_key(&retried_ls.id()));
        assert!(phase1_meta.pending_delete.contains_key(&late_cc.id()));
        assert_eq!(phase1_meta.checkpoint_count, 50);

        assert_eq!(unpend_key(&mut phase1_meta, &retried_ls.id()), Ok(true));
        assert_eq!(unpend_key(&mut phase1_meta, &retried_ls.id()), Ok(false));
        assert_eq!(unpend_key(&mut phase1_meta, &late_cc.id()), Ok(true));
        assert_eq!(phase1_meta.checkpoint_count, 48);

        entries[0] = ls_entry(7, 2_000, None, LnSendActivityStatus::Pending, false);
        entries[1] = ActivityEntry {
            created_at_secs: 8,
            finalized: true,
            kind: ActivityKind::ChannelClose {
                channel_id: channel_id(9),
                claimed: SignedMsat(95_000),
                closing_type: ClosingType::Cooperative {
                    channel_balance: Some(Msat(100_000)),
                },
                fee: Some(Msat(1_000)),
                funding_txo: Some(outpoint(9, 0)),
                status: CloseActivityStatus::Settled,
                unlock_height: None,
            },
        };
        let updated_balance = Msat(settled_balance.0 + 5_000);

        let CheckpointPlan::ResumeDelete {
            pending_delete,
            cleared_meta,
        } = plan_checkpoint(&phase1_meta, cap, &entries, 101).unwrap()
        else {
            panic!("expected ResumeDelete plan");
        };
        entries.retain(|entry| !pending_delete.contains_key(&entry.id()));
        assert!(entries.iter().any(|entry| entry.id() == retried_ls.id()));
        assert!(entries.iter().any(|entry| entry.id() == late_cc.id()));
        let final_sum = entries_net_delta_sum(&entries, &cleared_meta.pending_delete).unwrap();
        assert_eq!(
            accounting_residual(updated_balance, &cleared_meta, final_sum),
            Ok(Some(SignedMsat::ZERO))
        );
    }

    #[test]
    fn checked_arithmetic_returns_named_errors_on_overflow_and_underflow() {
        assert_eq!(
            settled_delta_adjustment(SignedMsat(i128::MIN), SignedMsat(1)),
            Err(ActivityArithmeticError::SignedOverflow {
                lhs: SignedMsat(1),
                operation: ArithmeticOp::SettledDeltaAdjustment,
                rhs: SignedMsat(i128::MIN),
            })
        );
        assert_eq!(
            apply_checkpoint_phase1_to_settled_sum(SignedMsat(i128::MAX), SignedMsat(-1)),
            Err(ActivityArithmeticError::SignedOverflow {
                lhs: SignedMsat(i128::MAX),
                operation: ArithmeticOp::Phase1SettledSumSub,
                rhs: SignedMsat(-1),
            })
        );
        assert_eq!(
            channel_close_outcome(
                ClosingType::Cooperative {
                    channel_balance: Some(Msat(10)),
                },
                SignedMsat(i128::MIN),
                None,
                CloseActivityStatus::Settled,
                true,
            ),
            Err(ActivityArithmeticError::SignedOverflow {
                lhs: SignedMsat(i128::MIN),
                operation: ArithmeticOp::ChannelCloseDelta,
                rhs: SignedMsat(10),
            })
        );
        assert_eq!(
            channel_close_outcome(
                ClosingType::Cooperative {
                    channel_balance: Some(Msat(10)),
                },
                SignedMsat(i128::MIN),
                Some(Msat(0)),
                CloseActivityStatus::Settled,
                true,
            ),
            Err(ActivityArithmeticError::SignedOverflow {
                lhs: SignedMsat(10),
                operation: ArithmeticOp::ChannelCloseLoss,
                rhs: SignedMsat(i128::MIN),
            })
        );
    }

    #[test]
    fn reconciliation_arithmetic_returns_named_errors_on_overflow() {
        let sum_entries = [
            ActivityEntry {
                created_at_secs: 1,
                finalized: true,
                kind: ActivityKind::Unattributed {
                    delta: SignedMsat(i128::MAX),
                    episode: UnattributedId(1),
                },
            },
            ActivityEntry {
                created_at_secs: 2,
                finalized: true,
                kind: ActivityKind::Unattributed {
                    delta: SignedMsat(1),
                    episode: UnattributedId(2),
                },
            },
        ];
        assert_eq!(
            entries_net_delta_sum(&sum_entries, &BTreeMap::new()),
            Err(EntriesSumError::Arithmetic(
                ActivityArithmeticError::SignedOverflow {
                    lhs: SignedMsat(i128::MAX),
                    operation: ArithmeticOp::EntriesDeltaSum,
                    rhs: SignedMsat(1),
                }
            ))
        );

        let overflow_meta = ActivityMeta {
            opening_balance: Some(SignedMsat(i128::MAX)),
            checkpoint_balance: SignedMsat(1),
            checkpoint_count: 0,
            updated_at_secs: 1,
            pending_delete: BTreeMap::new(),
        };
        assert_eq!(
            accounting_residual(Msat(0), &overflow_meta, SignedMsat::ZERO),
            Err(ActivityArithmeticError::SignedOverflow {
                lhs: SignedMsat(i128::MAX),
                operation: ArithmeticOp::AccountedSum,
                rhs: SignedMsat(1),
            })
        );
        assert_eq!(
            reconcile_settled(&ReconcileInput {
                meta: &overflow_meta,
                settled_balance: Msat(0),
                entries_sum: SignedMsat::ZERO,
                corrupt_rows_present: false,
                unpriced_present: false,
                unattributed: UnattributedBudget::UnderCap {
                    next: UnattributedId(1),
                },
                now_secs: 1,
            }),
            Err(ActivityArithmeticError::SignedOverflow {
                lhs: SignedMsat(i128::MAX),
                operation: ArithmeticOp::AccountedSum,
                rhs: SignedMsat(1),
            })
        );
    }

    #[test]
    fn checkpoint_arithmetic_returns_named_errors_on_overflow_and_underflow() {
        let mut underflow_meta = ActivityMeta {
            opening_balance: Some(SignedMsat::ZERO),
            checkpoint_balance: SignedMsat::ZERO,
            checkpoint_count: 0,
            updated_at_secs: 1,
            pending_delete: BTreeMap::from([(
                ActivityId::Unattributed(UnattributedId(1)),
                SignedMsat::ZERO,
            )]),
        };
        assert_eq!(
            unpend_key(
                &mut underflow_meta,
                &ActivityId::Unattributed(UnattributedId(1))
            ),
            Err(ActivityArithmeticError::CountUnderflow { count: 0 })
        );
        assert_eq!(underflow_meta.pending_delete.len(), 1);

        let cap = MaxActivityEntries::new(50).unwrap();
        let mut prune_entries: Vec<_> = (0..50).map(|i| settled_lr(i, 1_000)).collect();
        prune_entries.push(ActivityEntry {
            created_at_secs: 51,
            finalized: true,
            kind: ActivityKind::Unattributed {
                delta: SignedMsat(i128::MAX),
                episode: UnattributedId(1),
            },
        });
        prune_entries.rotate_right(1);
        assert_eq!(
            plan_checkpoint(
                &ActivityMeta {
                    opening_balance: Some(SignedMsat::ZERO),
                    checkpoint_balance: SignedMsat(1),
                    checkpoint_count: 0,
                    updated_at_secs: 1,
                    pending_delete: BTreeMap::new(),
                },
                cap,
                &prune_entries,
                10,
            ),
            Err(ActivityArithmeticError::SignedOverflow {
                lhs: SignedMsat(i128::MAX),
                operation: ArithmeticOp::FoldedBatchDelta,
                rhs: SignedMsat(1_000),
            })
        );
    }

    fn any_ln_or_close_entry(seq: u64) -> impl Strategy<Value = ActivityEntry> {
        let id_byte = u8::try_from(seq % 256).unwrap_or(0);
        prop_oneof![
            (
                0..=5_000_000_u64,
                0..=5_000_000_i128,
                0..=100_000_u64,
                any::<bool>(),
            )
                .prop_map(move |(pre, claimed, fee, is_coop)| {
                    let closing_type = if is_coop {
                        ClosingType::Cooperative {
                            channel_balance: Some(Msat(pre)),
                        }
                    } else {
                        ClosingType::RemoteForce
                    };
                    ActivityEntry {
                        created_at_secs: seq,
                        finalized: true,
                        kind: ActivityKind::ChannelClose {
                            channel_id: channel_id(id_byte),
                            claimed: SignedMsat(claimed),
                            closing_type,
                            fee: Some(Msat(fee)),
                            funding_txo: Some(outpoint(id_byte, 0)),
                            status: CloseActivityStatus::Settled,
                            unlock_height: None,
                        },
                    }
                }),
            (1..=5_000_000_u64).prop_map(move |amount| settled_lr(seq, amount)),
            (
                1..=5_000_000_u64,
                0..=50_000_u64,
                prop_oneof![
                    Just(LnSendActivityStatus::Failed),
                    Just(LnSendActivityStatus::Pending),
                    Just(LnSendActivityStatus::Settled),
                ],
            )
                .prop_map(move |(amount, fee, status)| {
                    let finalized = status == LnSendActivityStatus::Settled;
                    ActivityEntry {
                        created_at_secs: seq,
                        finalized,
                        kind: ActivityKind::LnSend {
                            amount: Msat(amount),
                            failure: None,
                            fee: Some(Msat(fee)),
                            payment_hash: Some(PaymentHash(unique_id(seq).0)),
                            payment_id: unique_id(seq),
                            status,
                        },
                    }
                }),
        ]
    }

    fn any_onchain_or_misc_entry(seq: u64) -> impl Strategy<Value = ActivityEntry> {
        let id_byte = u8::try_from(seq % 256).unwrap_or(0);
        prop_oneof![
            (0..=1_000_000_u64, any::<bool>(), any::<bool>()).prop_map(
                move |(fee, is_canonical, finalized)| ActivityEntry {
                    created_at_secs: seq,
                    finalized,
                    kind: ActivityKind::AnchorBump {
                        channel_id: Some(channel_id(id_byte)),
                        confirmations: if finalized { FINALIZATION_DEPTH } else { 0 },
                        fee: Some(Msat(fee)),
                        is_canonical,
                        status: if finalized {
                            OnchainActivityStatus::Confirmed
                        } else {
                            OnchainActivityStatus::Unconfirmed
                        },
                        txid: txid(id_byte),
                    },
                }
            ),
            (1..=5_000_000_u64, any::<bool>()).prop_map(move |(amount, in_balance)| {
                ActivityEntry {
                    created_at_secs: seq,
                    finalized: true,
                    kind: ActivityKind::OnchainDeposit {
                        amount: Msat(amount),
                        confirmations: FINALIZATION_DEPTH,
                        in_balance,
                        payment_id: unique_id(seq),
                        status: OnchainActivityStatus::Confirmed,
                        txid: txid(id_byte),
                    },
                }
            }),
            (1..=5_000_000_u64, 0..=100_000_u64, 0..=5_000_000_u64).prop_map(
                move |(amount, fee, returned)| ActivityEntry {
                    created_at_secs: seq,
                    finalized: true,
                    kind: ActivityKind::OnchainSend {
                        address: "bcrt1qprop".to_string(),
                        amount: Some(Msat(amount)),
                        confirmations: FINALIZATION_DEPTH,
                        fee: Some(Msat(fee)),
                        id: OnchainSendId(unique_id(seq).0),
                        is_canonical: true,
                        returned_to_wallet: Msat(returned),
                        status: OnchainSendActivityStatus::Confirmed,
                        txid: Some(txid(id_byte)),
                    },
                }
            ),
            (1..=5_000_000_u64, 0..=100_000_u64).prop_map(move |(added, fee)| ActivityEntry {
                created_at_secs: seq,
                finalized: true,
                kind: ActivityKind::SpliceIn {
                    added: Msat(added),
                    confirmations: FINALIZATION_DEPTH,
                    fee: Msat(fee),
                    status: SpliceInActivityStatus::Confirmed,
                    txid: Some(txid(id_byte)),
                    user_splice_id: UserSpliceId(u128::from(seq)),
                },
            }),
            (-500_000..=500_000_i128).prop_map(move |delta| ActivityEntry {
                created_at_secs: seq,
                finalized: true,
                kind: ActivityKind::Unattributed {
                    delta: SignedMsat(delta),
                    episode: UnattributedId(seq),
                },
            }),
        ]
    }

    fn any_entry(seq: u64) -> impl Strategy<Value = ActivityEntry> {
        prop_oneof![any_ln_or_close_entry(seq), any_onchain_or_misc_entry(seq)]
    }

    proptest! {
        #[test]
        fn cooperative_close_satisfies_delta_equals_minus_fee_minus_close_loss(
            pre in 0..=100_000_000_u64,
            claimed in 0..=100_000_000_i128,
            fee in 0..=10_000_000_u64,
        ) {
            let outcome = channel_close_outcome(
                ClosingType::Cooperative {
                    channel_balance: Some(Msat(pre)),
                },
                SignedMsat(claimed),
                Some(Msat(fee)),
                CloseActivityStatus::Settled,
                true,
            )
            .unwrap();
            let Priced::Known(delta) = outcome.net_delta else {
                prop_assert!(false, "cooperative close must have Known delta");
                return Ok(());
            };
            let loss = outcome.close_loss.unwrap();
            prop_assert_eq!(delta.0, -(i128::from(fee) + loss.0));
        }

        #[test]
        fn batch_sweep_split_conserves_fee_is_within_one_sat_and_is_permutation_invariant(
            raw in prop::collection::vec((any::<u8>(), 0..=10_000_000_u64), 1..=8),
            total_fee in 0..=1_000_000_u64,
        ) {
            let inputs: Vec<_> = raw
                .iter()
                .map(|&(id, amount)| BatchSweepInput {
                    channel_id: channel_id(id),
                    amount: Sat(amount),
                })
                .collect();
            let mut reversed = inputs.clone();
            reversed.reverse();

            let alloc = split_batch_sweep_fee(&inputs, Sat(total_fee));
            let alloc_rev = split_batch_sweep_fee(&reversed, Sat(total_fee));
            prop_assert_eq!(&alloc, &alloc_rev);

            let fee_sum: u64 = alloc.iter().map(|a| a.fee.0).sum();
            let input_sum: u64 = alloc.iter().map(|a| a.input.0).sum();
            let claimed_sum: i128 = alloc.iter().map(|a| a.claimed.0).sum();
            prop_assert_eq!(fee_sum, total_fee);
            prop_assert_eq!(claimed_sum, (i128::from(input_sum) - i128::from(total_fee)) * 1_000);

            if input_sum > 0 {
                for a in &alloc {
                    let exact_floor = (u128::from(a.input.0) * u128::from(total_fee)) / u128::from(input_sum);
                    prop_assert!(u128::from(a.fee.0) == exact_floor || u128::from(a.fee.0) == exact_floor + 1);
                }
            }
        }

        #[test]
        fn reconciliation_always_matches_settled_balance_to_exact_msat(
            raw_entries in prop::collection::vec(0..=100_u8, 0..=20),
            settled_balance in 0..=100_000_000_u64,
            opening in -10_000_000..=10_000_000_i128,
            checkpoint in -10_000_000..=10_000_000_i128,
            start_from_none in any::<bool>(),
            unattributed_count in 0..=(MAX_UNATTRIBUTED_ENTRIES + 4),
        ) {
            let mut list: Vec<ActivityEntry> = raw_entries
                .into_iter()
                .enumerate()
                .map(|(i, tag)| {
                    let seq = i as u64 + 1;
                    let delta_unit = u64::from(tag) * 1_000;
                    match tag % 8 {
                        0 => ActivityEntry {
                            created_at_secs: seq,
                            finalized: true,
                            kind: ActivityKind::AnchorBump {
                                channel_id: None,
                                confirmations: FINALIZATION_DEPTH,
                                fee: Some(Msat(delta_unit)),
                                is_canonical: true,
                                status: OnchainActivityStatus::Confirmed,
                                txid: txid(u8::try_from(seq % 256).unwrap_or(0)),
                            },
                        },
                        1 => ActivityEntry {
                            created_at_secs: seq,
                            finalized: true,
                            kind: ActivityKind::ChannelClose {
                                channel_id: channel_id(u8::try_from(seq % 256).unwrap_or(0)),
                                claimed: SignedMsat(i128::from(delta_unit)),
                                closing_type: if tag % 16 == 1 {
                                    ClosingType::Cooperative {
                                        channel_balance: Some(Msat(delta_unit + 1_000)),
                                    }
                                } else {
                                    ClosingType::LocalForce
                                },
                                fee: Some(Msat(500)),
                                funding_txo: None,
                                status: CloseActivityStatus::Settled,
                                unlock_height: None,
                            },
                        },
                        2 => settled_lr(seq, delta_unit + 1),
                        3 => ls_entry(
                            u8::try_from(seq % 256).unwrap_or(0),
                            delta_unit + 1,
                            Some(100),
                            LnSendActivityStatus::Settled,
                            true,
                        ),
                        4 => ActivityEntry {
                            created_at_secs: seq,
                            finalized: true,
                            kind: ActivityKind::OnchainDeposit {
                                amount: Msat(delta_unit + 1),
                                confirmations: FINALIZATION_DEPTH,
                                in_balance: true,
                                payment_id: unique_id(seq),
                                status: OnchainActivityStatus::Confirmed,
                                txid: txid(u8::try_from(seq % 256).unwrap_or(0)),
                            },
                        },
                        5 => ActivityEntry {
                            created_at_secs: seq,
                            finalized: true,
                            kind: ActivityKind::OnchainSend {
                                address: "bcrt1q".to_string(),
                                amount: Some(Msat(delta_unit + 500)),
                                confirmations: FINALIZATION_DEPTH,
                                fee: Some(Msat(200)),
                                id: OnchainSendId(unique_id(seq).0),
                                is_canonical: true,
                                returned_to_wallet: Msat(200),
                                status: OnchainSendActivityStatus::Confirmed,
                                txid: Some(txid(u8::try_from(seq % 256).unwrap_or(0))),
                            },
                        },
                        6 => ActivityEntry {
                            created_at_secs: seq,
                            finalized: true,
                            kind: ActivityKind::SpliceIn {
                                added: Msat(delta_unit + 1_000),
                                confirmations: FINALIZATION_DEPTH,
                                fee: Msat(300),
                                status: SpliceInActivityStatus::Confirmed,
                                txid: Some(txid(u8::try_from(seq % 256).unwrap_or(0))),
                                user_splice_id: UserSpliceId(u128::from(seq)),
                            },
                        },
                        _ => ActivityEntry {
                            created_at_secs: seq,
                            finalized: true,
                            kind: ActivityKind::Unattributed {
                                delta: SignedMsat(i128::from(delta_unit) - 50_000),
                                episode: UnattributedId(seq),
                            },
                        },
                    }
                })
                .collect();

            let newest_unattributed = (unattributed_count > 0).then(|| {
                let id = UnattributedId(500_000);
                list.push(ActivityEntry {
                    created_at_secs: 500_000,
                    finalized: true,
                    kind: ActivityKind::Unattributed {
                        delta: SignedMsat(123),
                        episode: id,
                    },
                });
                id
            });

            let mut meta = ActivityMeta {
                opening_balance: if start_from_none { None } else { Some(SignedMsat(opening)) },
                checkpoint_balance: SignedMsat(checkpoint),
                checkpoint_count: 0,
                updated_at_secs: 1,
                pending_delete: BTreeMap::new(),
            };
            let sum = entries_net_delta_sum(&list, &meta.pending_delete).unwrap();
            let outcome = reconcile_settled(&ReconcileInput {
                meta: &meta,
                settled_balance: Msat(settled_balance),
                entries_sum: sum,
                corrupt_rows_present: false,
                unpriced_present: false,
                unattributed: UnattributedBudget::from_state(
                    unattributed_count,
                    newest_unattributed,
                    UnattributedId(999_999),
                ),
                now_secs: 42,
            })
            .unwrap();
            match outcome {
                ReconcileOutcome::Balanced => {}
                ReconcileOutcome::SetOpeningBalance { opening_balance } => {
                    prop_assert!(start_from_none);
                    meta.opening_balance = Some(opening_balance);
                }
                ReconcileOutcome::EmitUnattributed(entry) => {
                    prop_assert!(!start_from_none);
                    list.push(entry);
                }
                ReconcileOutcome::CoalesceUnattributed {
                    id,
                    delta_adjustment,
                } => {
                    prop_assert!(!start_from_none);
                    prop_assert!(unattributed_count >= MAX_UNATTRIBUTED_ENTRIES);
                    let target = list
                        .iter_mut()
                        .find(|entry| entry.id() == ActivityId::Unattributed(id))
                        .unwrap();
                    let ActivityKind::Unattributed { delta, .. } = &mut target.kind else {
                        prop_assert!(false, "expected Unattributed entry");
                        return Ok(());
                    };
                    *delta = delta.checked_add(delta_adjustment).unwrap();
                }
                ReconcileOutcome::Suspended { .. } => {
                    prop_assert!(false, "unexpected suspension");
                }
            }
            let final_sum = entries_net_delta_sum(&list, &meta.pending_delete).unwrap();
            prop_assert_eq!(
                accounting_residual(Msat(settled_balance), &meta, final_sum),
                Ok(Some(SignedMsat::ZERO))
            );
        }

        #[test]
        fn reconcile_handles_generated_mixed_activity_kinds(
            entries in prop::collection::vec(0_u64..15, 0..=15)
                .prop_flat_map(|seqs| {
                    seqs.into_iter()
                        .enumerate()
                        .map(|(i, _)| any_entry(i as u64 + 1))
                        .collect::<Vec<_>>()
                }),
            settled_balance in 0..=50_000_000_u64,
        ) {
            let meta = ActivityMeta {
                opening_balance: Some(SignedMsat(1_000_000)),
                checkpoint_balance: SignedMsat(0),
                checkpoint_count: 0,
                updated_at_secs: 1,
                pending_delete: BTreeMap::new(),
            };
            let sum = entries_net_delta_sum(&entries, &meta.pending_delete).unwrap();
            let outcome = reconcile_settled(&ReconcileInput {
                meta: &meta,
                settled_balance: Msat(settled_balance),
                entries_sum: sum,
                corrupt_rows_present: false,
                unpriced_present: false,
                unattributed: UnattributedBudget::UnderCap {
                    next: UnattributedId(10_000),
                },
                now_secs: 99,
            })
            .unwrap();
            let mut updated = entries;
            if let ReconcileOutcome::EmitUnattributed(entry) = outcome {
                updated.push(entry);
            }
            let final_sum = entries_net_delta_sum(&updated, &meta.pending_delete).unwrap();
            prop_assert_eq!(
                accounting_residual(Msat(settled_balance), &meta, final_sum),
                Ok(Some(SignedMsat::ZERO))
            );
        }

        #[test]
        fn checkpoint_crash_and_partial_deletes_preserve_exact_reconciliation(
            cap_entries in 50..=120_usize,
            total_entries in 51..=200_usize,
            pending_count in 0..=10_usize,
            deleted_before_restart in 0..=PRUNE_BATCH,
            opening in -1_000_000..=1_000_000_i128,
        ) {
            let cap = MaxActivityEntries::new(cap_entries).unwrap();
            let mut entries: Vec<ActivityEntry> = (0..total_entries)
                .map(|i| {
                    let seq = i as u64 + 1;
                    if i < pending_count {
                        ActivityEntry {
                            created_at_secs: seq,
                            finalized: false,
                            kind: ActivityKind::LnSend {
                                amount: Msat(1_000 + seq),
                                failure: None,
                                fee: None,
                                payment_hash: Some(PaymentHash(unique_id(seq).0)),
                                payment_id: unique_id(seq),
                                status: LnSendActivityStatus::Pending,
                            },
                        }
                    } else {
                        settled_lr(seq, 1_000 + seq * 17)
                    }
                })
                .collect();
            let mut meta = ActivityMeta {
                opening_balance: Some(SignedMsat(opening)),
                checkpoint_balance: SignedMsat(0),
                checkpoint_count: 0,
                updated_at_secs: 1,
                pending_delete: BTreeMap::new(),
            };
            let initial_sum = entries_net_delta_sum(&entries, &meta.pending_delete).unwrap();
            let settled_balance = Msat(
                u64::try_from((opening + initial_sum.0).max(0)).unwrap_or(0)
            );
            meta.opening_balance = Some(SignedMsat(i128::from(settled_balance.0) - initial_sum.0));

            let plan = plan_checkpoint(&meta, cap, &entries, 10).unwrap();
            match plan {
                CheckpointPlan::NoOp => {
                    prop_assert!(
                        entries.len() <= cap.get()
                            || entries.iter().all(|e| !e.is_foldable())
                    );
                }
                CheckpointPlan::Prune {
                    folded_ids,
                    folded_delta,
                    phase2_meta,
                } => {
                    let phase1_meta = legacy_phase1_meta(&phase2_meta, &folded_ids, &entries);
                    for id in &folded_ids {
                        let entry = entries.iter().find(|e| e.id() == *id).unwrap();
                        prop_assert!(entry.status() != ActivityStatus::Pending);
                    }
                    let sum_p1 = entries_net_delta_sum(&entries, &phase1_meta.pending_delete).unwrap();
                    prop_assert_eq!(
                        Ok(sum_p1),
                        apply_checkpoint_phase1_to_settled_sum(initial_sum, folded_delta)
                    );
                    prop_assert_eq!(
                        accounting_residual(settled_balance, &phase1_meta, sum_p1),
                        Ok(Some(SignedMsat::ZERO))
                    );

                    let partially_deleted: BTreeSet<_> = folded_ids
                        .iter()
                        .take(deleted_before_restart)
                        .copied()
                        .collect();
                    entries.retain(|e| !partially_deleted.contains(&e.id()));

                    let resumed = plan_checkpoint(&phase1_meta, cap, &entries, 20).unwrap();
                    let CheckpointPlan::ResumeDelete {
                        pending_delete,
                        cleared_meta,
                    } = resumed
                    else {
                        prop_assert!(false, "expected ResumeDelete after Phase 1 crash");
                        return Ok(());
                    };
                    prop_assert_eq!(cleared_meta.checkpoint_balance, phase2_meta.checkpoint_balance);
                    prop_assert_eq!(cleared_meta.checkpoint_count, phase2_meta.checkpoint_count);
                    prop_assert!(cleared_meta.pending_delete.is_empty());

                    entries.retain(|e| !pending_delete.contains_key(&e.id()));
                    let sum_after = entries_net_delta_sum(&entries, &cleared_meta.pending_delete).unwrap();
                    prop_assert_eq!(
                        accounting_residual(settled_balance, &cleared_meta, sum_after),
                        Ok(Some(SignedMsat::ZERO))
                    );
                }
                CheckpointPlan::ResumeDelete { .. } => {
                    prop_assert!(false, "unexpected ResumeDelete with empty pending_delete");
                }
            }
        }
    }
}
