//! Spec 01, Invoices and sends; spec 04, Key layout, startup repair and three-phase expiry:
//! the wallet's `tender/invoices` and `tender/open_invoices` records in LDK Node's store.

use std::cell::LazyCell;
use std::collections::HashSet;
use std::future::Future;
use std::time::{Duration, SystemTime, SystemTimeError, UNIX_EPOCH};

use tender_core::cursor::InvoiceCursor;
use tender_core::error::ErrorKind;
use tender_core::invoice::{InvoiceState as CoreState, Paid, WAKE_CAP, deadline, state, unexpired};
use tender_core::scan::description_of;
use tender_ldk_engine::io::MAX_BATCH_OPS;
use tender_ldk_engine::lightning::io;
use tender_ldk_engine::lightning::util::persist::PageToken;
use tender_ldk_engine::lightning_invoice::Bolt11Invoice;
use tender_ldk_engine::lightning_types::payment::PaymentHash;
use tender_ldk_engine::payment::{InboundPaymentBatchItem, InboundPaymentLookup};
use tender_ldk_engine::{Node, NodeError};
use tokio::task::JoinError;

use crate::Wallet;
use crate::activity_store::ActivityStoreError;
use crate::kv::{
    self, Capacity, InvoiceRecord, KvError, KvOperation, KvStore, OpenInvoice, RecordDecodeError,
    parse_payment_hash_key,
};
use crate::onchain_sends::SettleError;
use crate::receive::{LookupArrival, arrival_from_lookup};
use crate::wait::FailedBack;

#[derive(Debug, thiserror::Error)]
pub enum InvoiceError {
    #[error("a payment to invoice {payment_hash} is being claimed")]
    ClaimInProgress { payment_hash: PaymentHash },
    #[error("reading invoice {payment_hash}: the clock is before the Unix epoch")]
    Clock {
        payment_hash: PaymentHash,
        #[source]
        source: SystemTimeError,
    },
    #[error(transparent)]
    Kv(KvError),
    #[error("reading the node's payments for invoice {payment_hash}: the node is not running")]
    NotRunning {
        payment_hash: PaymentHash,
        #[source]
        source: NodeError,
    },
    #[error("reading the node's payments for invoice {payment_hash}")]
    Payments {
        payment_hash: PaymentHash,
        #[source]
        source: NodeError,
    },
    #[error("reading invoice {payment_hash}: the runtime shut down")]
    Shutdown {
        payment_hash: PaymentHash,
        #[source]
        source: JoinError,
    },
    #[error("invoice {payment_hash} was paid but the node recorded no amount for it")]
    Unrecorded { payment_hash: PaymentHash },
}

impl InvoiceError {
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::ClaimInProgress { .. } | Self::NotRunning { .. } | Self::Shutdown { .. } => {
                ErrorKind::Transient
            }
            Self::Clock { .. } | Self::Kv(_) | Self::Payments { .. } | Self::Unrecorded { .. } => {
                ErrorKind::Internal
            }
        }
    }
}

/// Why a cursor supplied to [`Wallet::invoices`] was rejected.
#[derive(Debug, thiserror::Error)]
pub enum InvalidCursorCause {
    #[error("cursor bytes are not valid UTF-8")]
    NotUtf8(#[source] std::string::FromUtf8Error),
    #[error("the store rejected the cursor")]
    Rejected(#[source] std::io::Error),
}

/// Why one entry in a page of invoices could not be returned as an [`Invoice`].
#[derive(Debug, thiserror::Error)]
pub enum InvoiceEntryError {
    #[error("a payment to invoice {payment_hash} is being claimed")]
    ClaimInProgress { payment_hash: PaymentHash },
    #[error("reading the node's payments for invoice {payment_hash}")]
    CorruptPaymentRecord {
        payment_hash: PaymentHash,
        #[source]
        source: NodeError,
    },
    #[error(transparent)]
    CorruptRecord(KvError),
    #[error("listed key {key:?} in tender/invoices is not a payment hash")]
    InvalidKey { key: String },
    #[error("listed invoice {payment_hash} was not found when read")]
    MissingRecord { payment_hash: PaymentHash },
    #[error(transparent)]
    UnreadableValue(KvError),
    #[error("invoice {payment_hash} was paid but the node recorded no amount for it")]
    Unrecorded { payment_hash: PaymentHash },
}

impl InvoiceEntryError {
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::ClaimInProgress { .. } => ErrorKind::Transient,
            Self::CorruptPaymentRecord { .. }
            | Self::CorruptRecord(_)
            | Self::InvalidKey { .. }
            | Self::MissingRecord { .. }
            | Self::UnreadableValue(_)
            | Self::Unrecorded { .. } => ErrorKind::Internal,
        }
    }
}

/// One entry in a page of invoices, in store creation order.
#[derive(Debug)]
pub enum InvoiceEntry {
    Invoice {
        created_at: Duration,
        invoice: Invoice,
    },
    Problem {
        created_at: Option<Duration>,
        error: InvoiceEntryError,
        payment_hash: Option<PaymentHash>,
    },
}

/// One page of invoices returned by [`Wallet::invoices`].
#[derive(Debug)]
pub struct InvoicePage {
    pub entries: Vec<InvoiceEntry>,
    pub next: Option<InvoiceCursor>,
}

/// Why listing a page of invoices failed.
#[derive(Debug, thiserror::Error)]
pub enum InvoicesError {
    #[error("reading a page of invoices: the clock is before the Unix epoch")]
    Clock {
        next: Option<InvoiceCursor>,
        #[source]
        source: SystemTimeError,
    },
    #[error("invalid invoice cursor {cursor}")]
    InvalidCursor {
        cursor: InvoiceCursor,
        #[source]
        source: InvalidCursorCause,
    },
    #[error("reading an invoice record")]
    Kv {
        next: Option<InvoiceCursor>,
        #[source]
        source: KvError,
    },
    #[error("listing invoices")]
    List {
        #[source]
        source: KvError,
    },
    #[error(
        "reading the node's payments for a page of invoices: asked for {asked} hashes, got \
         {answered} answers that do not match them in order"
    )]
    LookupMismatch {
        next: Option<InvoiceCursor>,
        asked: usize,
        answered: usize,
    },
    #[error("reading the node's payments for a page of invoices: the node is not running")]
    NotRunning {
        next: Option<InvoiceCursor>,
        #[source]
        source: NodeError,
    },
    #[error("reading the node's payments for a page of invoices")]
    Payments {
        next: Option<InvoiceCursor>,
        #[source]
        source: NodeError,
    },
    #[error("reading a page of invoices: the runtime shut down")]
    Shutdown {
        next: Option<InvoiceCursor>,
        #[source]
        source: JoinError,
    },
}

/// Next-page cursor attached to a page failure once key listing succeeded.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PageNext<'a> {
    Cursor(&'a InvoiceCursor),
    LastPage,
}

impl InvoicesError {
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::InvalidCursor { .. } => ErrorKind::Rule,
            Self::NotRunning { .. } | Self::Shutdown { .. } => ErrorKind::Transient,
            Self::Clock { .. }
            | Self::Kv { .. }
            | Self::List { .. }
            | Self::LookupMismatch { .. }
            | Self::Payments { .. } => ErrorKind::Internal,
        }
    }

    /// The next cursor once key listing succeeded; `None` when the cursor was invalid or listing
    /// failed.
    pub fn next(&self) -> Option<PageNext<'_>> {
        match self {
            Self::InvalidCursor { .. } | Self::List { .. } => None,
            Self::Clock { next, .. }
            | Self::Kv { next, .. }
            | Self::LookupMismatch { next, .. }
            | Self::NotRunning { next, .. }
            | Self::Payments { next, .. }
            | Self::Shutdown { next, .. } => {
                Some(next.as_ref().map_or(PageNext::LastPage, PageNext::Cursor))
            }
        }
    }
}

/// What an invoice is when read.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InvoiceState {
    Expired,
    Open {
        /// Why its latest payment was failed back.
        failure: Option<FailedBack>,
    },
    Paid(Paid),
}

impl InvoiceState {
    /// The invoice in `state`, with the `recorded` failure only if it is open.
    fn new(state: CoreState, recorded: Option<FailedBack>) -> Self {
        match state {
            CoreState::Expired => Self::Expired,
            CoreState::Open => Self::Open { failure: recorded },
            CoreState::Paid(paid) => Self::Paid(paid),
        }
    }
}

/// An invoice the wallet made, and its state when it was read.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Invoice {
    bolt11: Bolt11Invoice,
    raw: String,
    state: InvoiceState,
}

impl Invoice {
    pub fn new(bolt11: Bolt11Invoice, state: InvoiceState) -> Self {
        let raw = bolt11.to_string();
        Self { bolt11, raw, state }
    }

    pub(crate) fn from_raw(bolt11: Bolt11Invoice, raw: String, state: InvoiceState) -> Self {
        Self { bolt11, raw, state }
    }

    pub fn bolt11(&self) -> &Bolt11Invoice {
        &self.bolt11
    }

    /// The BOLT11 text as stored or encoded.
    pub fn as_str(&self) -> &str {
        &self.raw
    }

    pub fn state(&self) -> InvoiceState {
        self.state
    }

    /// As [`description_of`] gives it.
    pub fn description(&self) -> String {
        description_of(&self.bolt11)
    }
}

/// Atomically records `invoice` in `tender/open_invoices/<h>` and `tender/invoices/<h>` (spec 04).
pub(crate) async fn record(
    kv: &KvStore,
    invoice: &Bolt11Invoice,
    capacity: Capacity,
) -> Result<Option<Duration>, KvError> {
    let payment_hash = invoice.payment_hash();
    let ends = invoice.expires_at().and_then(deadline);
    let mut ops = Vec::with_capacity(2);
    if let Some(ends) = ends {
        ops.push(kv::write_open_invoice_op(payment_hash, ends, capacity));
    }
    ops.push(kv::write_invoice_op(
        payment_hash,
        &invoice.to_string(),
        None,
    ));
    kv.write_batch_kv(ops).await?;
    Ok(ends)
}

/// Whether an invoice the wallet bought capacity for is recorded as unpaid and is unexpired at
/// `now`, since the Unix epoch. Undecodable records are passed over (spec 04).
pub(crate) async fn bought_open(kv: &KvStore, now: Duration) -> Result<bool, KvError> {
    for key in kv.list_open_invoices().await? {
        let Some(payment_hash) = parse_payment_hash_key(&key) else {
            continue;
        };
        match kv.read_open_invoice(payment_hash).await {
            Err(KvError::CorruptRecord {
                secondary,
                key,
                source,
            }) => log::warn!(
                "passing over undecodable record {}/{secondary}/{key}: {source}",
                kv::PRIMARY
            ),
            Err(error) => return Err(error),
            Ok(Some(OpenInvoice {
                deadline,
                capacity: Capacity::Bought,
            })) if unexpired(deadline, now) => return Ok(true),
            Ok(_) => {}
        }
    }
    Ok(false)
}

/// Why a node lookup gives an invoice no state.
#[derive(Debug)]
enum LookupStateError {
    ClaimInProgress,
    Unrecorded,
}

/// The state of `bolt11` given `lookup`. `now` is read only if the lookup yields a state, and its
/// failure is the inner error.
fn state_from_lookup<E>(
    bolt11: &Bolt11Invoice,
    now: impl FnOnce() -> Result<Duration, E>,
    lookup: InboundPaymentLookup,
) -> Result<Result<CoreState, E>, LookupStateError> {
    let paid = match arrival_from_lookup(lookup, bolt11.payment_hash()) {
        LookupArrival::ClaimInProgress => return Err(LookupStateError::ClaimInProgress),
        LookupArrival::Claimed(paid) => Some(paid),
        LookupArrival::None => None,
        LookupArrival::Unrecorded => return Err(LookupStateError::Unrecorded),
    };
    Ok(now().map(|now| state(bolt11.expires_at(), now, paid)))
}

/// The state now of the recorded invoice `bolt11`.
fn state_of_with(
    bolt11: &Bolt11Invoice,
    now: impl FnOnce() -> Result<Duration, SystemTimeError>,
    lookup: impl FnOnce(&PaymentHash) -> Result<InboundPaymentLookup, NodeError>,
) -> Result<CoreState, InvoiceError> {
    let payment_hash = bolt11.payment_hash();
    let arrived = lookup(&payment_hash).map_err(|source| match source {
        NodeError::NotRunning => InvoiceError::NotRunning {
            payment_hash,
            source,
        },
        source => InvoiceError::Payments {
            payment_hash,
            source,
        },
    })?;
    state_from_lookup(bolt11, now, arrived)
        .map_err(|error| match error {
            LookupStateError::ClaimInProgress => InvoiceError::ClaimInProgress { payment_hash },
            LookupStateError::Unrecorded => InvoiceError::Unrecorded { payment_hash },
        })?
        .map_err(|source| InvoiceError::Clock {
            payment_hash,
            source,
        })
}

fn unix_now() -> Result<Duration, SystemTimeError> {
    SystemTime::now().duration_since(UNIX_EPOCH)
}

/// The state now of the recorded invoice `bolt11`; blocking.
fn state_of(node: &Node, bolt11: &Bolt11Invoice) -> Result<CoreState, InvoiceError> {
    state_of_with(bolt11, unix_now, |hash| node.inbound_payment_by_hash(hash))
}

#[cfg(test)]
pub(crate) async fn read(
    node: &Node,
    kv: &KvStore,
    payment_hash: PaymentHash,
) -> Result<Option<Invoice>, InvoiceError> {
    let Some(InvoiceRecord {
        bolt11,
        raw,
        failure,
    }) = kv.invoice(payment_hash).await.map_err(InvoiceError::Kv)?
    else {
        return Ok(None);
    };
    let core_state = state_of(node, &bolt11)?;
    Ok(Some(Invoice::from_raw(
        bolt11,
        raw,
        InvoiceState::new(core_state, failure),
    )))
}

/// What happened to a payment for an invoice, as the wallet's records take it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Change {
    FailedBack(FailedBack),
    Received,
}

/// What to do to an invoice's record.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Rewrite {
    /// Write it without the failure it holds.
    Clear,
    Keep,
    /// Write it with this failure.
    Record(FailedBack),
}

/// What to do to an invoice's record, given the failure it holds and what happened. A read
/// shows a failure only while the invoice is open, so the record need not know its state.
fn rewrite(recorded: Option<FailedBack>, change: Change) -> Rewrite {
    match (change, recorded) {
        (Change::FailedBack(reason), Some(held)) if reason == held => Rewrite::Keep,
        (Change::FailedBack(reason), _) => Rewrite::Record(reason),
        (Change::Received, None) => Rewrite::Keep,
        (Change::Received, Some(_)) => Rewrite::Clear,
    }
}

/// The wallet's records could not be read or written, so a change to them is not recorded.
#[derive(Debug, thiserror::Error)]
pub enum RecordError {
    #[error(transparent)]
    Kv(KvError),
    #[error("reading the node's payments to check invoice state")]
    Payments(#[source] NodeError),
    #[error("reading the node's record of the failed send")]
    Send(#[source] NodeError),
    #[error("reading the node's record of the failed send: its task did not finish")]
    SendUnfinished(#[source] JoinError),
}

/// Exclusive startup repair failed before the wallet could begin serving (spec 04).
#[derive(Debug, thiserror::Error)]
pub enum RepairError {
    #[error("repairing activity feed during startup repair")]
    Activity(#[source] ActivityStoreError),
    #[error("reading node state for activity feed during startup repair")]
    ActivityNode(#[source] NodeError),
    #[error("repairing open invoices: the clock is before the Unix epoch")]
    Clock(#[source] SystemTimeError),
    #[error(transparent)]
    Kv(KvError),
    #[error("decoding legacy queued events during startup repair: {0}")]
    LegacyEventsDecode(tender_ldk_engine::lightning::ln::msgs::DecodeError),
    #[error("reconciling sends on chain during startup repair")]
    OnchainSend(#[source] SettleError),
    #[error("reading the node's payments for invoice {payment_hash} during startup repair")]
    Payments {
        payment_hash: PaymentHash,
        #[source]
        source: NodeError,
    },
    #[error("reading the node's record of failed send {payment_hash} during startup repair")]
    Send {
        payment_hash: PaymentHash,
        #[source]
        source: NodeError,
    },
}

/// Records `change` in `tender/invoices/<h>` and, for `Received`, removes `tender/open_invoices/<h>`
/// atomically; undecodable records are left untouched (spec 04).
pub(crate) async fn change(
    kv: &KvStore,
    payment_hash: PaymentHash,
    change: Change,
) -> Result<(), KvError> {
    let record = match kv.invoice(payment_hash).await {
        Err(KvError::CorruptRecord {
            secondary,
            key,
            source,
        }) => {
            log::warn!(
                "passing over undecodable record {}/{secondary}/{key}: {source}",
                kv::PRIMARY
            );
            return Ok(());
        }
        Err(error) => return Err(error),
        Ok(None) => return Ok(()),
        Ok(Some(record)) => record,
    };
    let mut ops = Vec::with_capacity(2);
    match rewrite(record.failure, change) {
        Rewrite::Clear => ops.push(kv::write_invoice_op(payment_hash, &record.raw, None)),
        Rewrite::Keep => {}
        Rewrite::Record(reason) => ops.push(kv::write_invoice_op(
            payment_hash,
            &record.raw,
            Some(reason),
        )),
    }
    if matches!(change, Change::Received) {
        ops.push(kv::remove_open_invoice_op(payment_hash));
    }
    kv.write_batch_kv(ops).await
}

/// Repairs `tender/open_invoices` on startup and returns active deadlines to watch (spec 04).
pub(crate) async fn repair_open_invoices_with(
    kv: &KvStore,
    now: Duration,
    mut lookup: impl FnMut(&PaymentHash) -> Result<InboundPaymentLookup, NodeError>,
) -> Result<Vec<(PaymentHash, Duration)>, RepairError> {
    let keys = kv.list_open_invoices().await.map_err(RepairError::Kv)?;
    let mut removals = Vec::new();
    let mut deadlines = Vec::new();
    for key in keys {
        let Some(payment_hash) = parse_payment_hash_key(&key) else {
            continue;
        };
        // Undecodable open_invoices entries are left untouched (spec 04).
        match kv.read_open_invoice(payment_hash).await {
            Err(KvError::CorruptRecord {
                secondary,
                key,
                source,
            }) => {
                log::warn!(
                    "passing over undecodable record {}/{secondary}/{key}: {source}",
                    kv::PRIMARY
                );
                continue;
            }
            Err(error) => return Err(RepairError::Kv(error)),
            Ok(None) => continue,
            Ok(Some(_)) => {}
        }
        let invoice = match kv.invoice(payment_hash).await {
            Err(KvError::CorruptRecord {
                secondary,
                key,
                source,
            }) => {
                log::warn!(
                    "passing over undecodable record {}/{secondary}/{key}: {source}",
                    kv::PRIMARY
                );
                continue;
            }
            Err(error) => return Err(RepairError::Kv(error)),
            Ok(None) => {
                removals.push(payment_hash);
                continue;
            }
            Ok(Some(record)) => record.bolt11,
        };
        let found = lookup(&payment_hash).map_err(|source| RepairError::Payments {
            payment_hash,
            source,
        })?;
        match arrival_from_lookup(found, payment_hash) {
            LookupArrival::ClaimInProgress => {
                if let Some(ends) = invoice.expires_at().and_then(deadline) {
                    deadlines.push((payment_hash, ends));
                }
            }
            LookupArrival::Claimed(_) | LookupArrival::Unrecorded => {
                removals.push(payment_hash);
            }
            LookupArrival::None => match state(invoice.expires_at(), now, None) {
                CoreState::Expired | CoreState::Paid(_) => {
                    removals.push(payment_hash);
                }
                CoreState::Open => {
                    if let Some(ends) = invoice.expires_at().and_then(deadline) {
                        deadlines.push((payment_hash, ends));
                    }
                }
            },
        }
    }
    let mut seen = HashSet::with_capacity(removals.len());
    removals.retain(|hash| seen.insert(*hash));
    for chunk in removals.chunks(MAX_BATCH_OPS) {
        let ops = chunk
            .iter()
            .map(|&hash| kv::remove_open_invoice_op(hash))
            .collect();
        kv.write_batch_kv(ops).await.map_err(RepairError::Kv)?;
    }
    Ok(deadlines)
}

/// Repairs `tender/open_invoices` against `node` before the wallet begins serving (spec 04).
pub(crate) async fn repair_open_invoices(
    node: &Node,
    kv: &KvStore,
    now: Duration,
) -> Result<Vec<(PaymentHash, Duration)>, RepairError> {
    repair_open_invoices_with(kv, now, |hash| node.inbound_payment_by_hash(hash)).await
}

/// Classification of one due invoice in Phase 1 of three-phase expiry (spec 04).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DueAction {
    Claimed,
    Expired,
    Open(Duration),
    Skip,
}

/// Phase 3 outcome emitted only after Phase 1 reads and Phase 2 removals succeed (spec 04).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ExpiryOutcome {
    Expired,
    Open(Duration),
}

/// Error returned by the batch `Node::inbound_payment_by_hash` call in Phase 1.
#[derive(Debug)]
pub(crate) enum BatchLookupError {
    Payments {
        failed: PaymentHash,
        source: NodeError,
    },
    Unfinished(JoinError),
}

/// Error from Phase 1 or Phase 2 of three-phase expiry; zero `InvoiceExpired` are emitted.
#[derive(Debug)]
pub(crate) enum ExpireBatchError {
    Clock(SystemTimeError),
    Failed {
        failed: PaymentHash,
        payment_hashes: Vec<PaymentHash>,
        source: Box<RecordError>,
    },
    Unfinished {
        payment_hashes: Vec<PaymentHash>,
        source: JoinError,
    },
}

fn classify_due(bolt11: &Bolt11Invoice, lookup: InboundPaymentLookup, now: Duration) -> DueAction {
    match arrival_from_lookup(lookup, bolt11.payment_hash()) {
        LookupArrival::ClaimInProgress => bolt11
            .expires_at()
            .and_then(deadline)
            .map_or(DueAction::Skip, |ends| {
                DueAction::Open(ends.max(now.saturating_add(WAKE_CAP)))
            }),
        LookupArrival::Claimed(_) | LookupArrival::Unrecorded => DueAction::Claimed,
        LookupArrival::None => match state(bolt11.expires_at(), now, None) {
            CoreState::Expired => DueAction::Expired,
            CoreState::Open => bolt11
                .expires_at()
                .and_then(deadline)
                .map_or(DueAction::Skip, DueAction::Open),
            CoreState::Paid(_) => DueAction::Claimed,
        },
    }
}

/// Runs Phases 1 and 2 of three-phase expiry (spec 04), returning Phase 3 outcomes on success.
pub(crate) async fn expire_due_with<F>(
    kv: &KvStore,
    due: &[PaymentHash],
    now: impl FnOnce() -> Result<Duration, SystemTimeError>,
    lookup_batch: impl FnOnce(Vec<Bolt11Invoice>) -> F,
) -> Result<Vec<(PaymentHash, ExpiryOutcome)>, ExpireBatchError>
where
    F: Future<Output = Result<Vec<(Bolt11Invoice, InboundPaymentLookup)>, BatchLookupError>>,
{
    if due.is_empty() {
        return Ok(Vec::new());
    }

    let mut removals = Vec::new();
    let mut valid = Vec::new();
    for &payment_hash in due {
        match kv.invoice(payment_hash).await {
            Err(KvError::CorruptRecord {
                secondary,
                key,
                source,
            }) => {
                log::warn!(
                    "passing over undecodable record {}/{secondary}/{key}: {source}",
                    kv::PRIMARY
                );
            }
            Err(error) => {
                return Err(ExpireBatchError::Failed {
                    failed: payment_hash,
                    payment_hashes: due.to_vec(),
                    source: Box::new(RecordError::Kv(error)),
                });
            }
            Ok(None) => removals.push(payment_hash),
            Ok(Some(record)) => valid.push(record.bolt11),
        }
    }

    let looked_up = if valid.is_empty() {
        Vec::new()
    } else {
        match lookup_batch(valid).await {
            Err(BatchLookupError::Payments { failed, source }) => {
                return Err(ExpireBatchError::Failed {
                    failed,
                    payment_hashes: due.to_vec(),
                    source: Box::new(RecordError::Payments(source)),
                });
            }
            Err(BatchLookupError::Unfinished(source)) => {
                return Err(ExpireBatchError::Unfinished {
                    payment_hashes: due.to_vec(),
                    source,
                });
            }
            Ok(found) => found,
        }
    };

    let at = now().map_err(ExpireBatchError::Clock)?;
    let mut outcomes = Vec::new();
    for (bolt11, lookup) in looked_up {
        let payment_hash = bolt11.payment_hash();
        match classify_due(&bolt11, lookup, at) {
            DueAction::Claimed => removals.push(payment_hash),
            DueAction::Expired => {
                removals.push(payment_hash);
                outcomes.push((payment_hash, ExpiryOutcome::Expired));
            }
            DueAction::Open(ends) => outcomes.push((payment_hash, ExpiryOutcome::Open(ends))),
            DueAction::Skip => {}
        }
    }

    let mut seen = HashSet::with_capacity(removals.len());
    removals.retain(|hash| seen.insert(*hash));
    for (chunk_idx, chunk) in removals.chunks(MAX_BATCH_OPS).enumerate() {
        let Some(&failed) = chunk.first() else {
            continue;
        };
        let ops = chunk
            .iter()
            .map(|&hash| kv::remove_open_invoice_op(hash))
            .collect();
        if let Err(error) = kv.write_batch_kv(ops).await {
            let remaining_start = chunk_idx.saturating_mul(MAX_BATCH_OPS);
            let unresolved = removals
                .get(remaining_start..)
                .map(<[PaymentHash]>::to_vec)
                .unwrap_or_default();
            return Err(ExpireBatchError::Failed {
                failed,
                payment_hashes: unresolved,
                source: Box::new(RecordError::Kv(error)),
            });
        }
    }

    Ok(outcomes)
}

/// A store failure reading one listed invoice: a problem with that entry, or with the page.
fn classify_kv_error(
    payment_hash: PaymentHash,
    error: KvError,
    next: Option<&InvoiceCursor>,
) -> Result<InvoiceEntry, InvoicesError> {
    let problem = |error| InvoiceEntry::Problem {
        created_at: None,
        error,
        payment_hash: Some(payment_hash),
    };
    match error {
        kv @ KvError::CorruptRecord {
            source: RecordDecodeError::UnreadableValue(_),
            ..
        } => Ok(problem(InvoiceEntryError::UnreadableValue(kv))),
        kv @ KvError::CorruptRecord { .. } => Ok(problem(InvoiceEntryError::CorruptRecord(kv))),
        kv @ (KvError::Io { .. }
        | KvError::NewerMigration { .. }
        | KvError::NewerSchema { .. }
        | KvError::OrphanData { .. }
        | KvError::TenderNamespaceMissing { .. }
        | KvError::UnexpectedMigration { .. }
        | KvError::WrongNetwork { .. }) => Err(InvoicesError::Kv {
            next: next.cloned(),
            source: kv,
        }),
    }
}

/// Why the one node lookup for a page of invoices failed.
#[derive(Debug)]
enum PageLookupError {
    Mismatched { asked: usize, answered: usize },
    NotRunning(NodeError),
    Payments(NodeError),
    Shutdown(JoinError),
}

impl PageLookupError {
    fn node(source: NodeError) -> Self {
        match source {
            NodeError::NotRunning => Self::NotRunning(source),
            source => Self::Payments(source),
        }
    }

    fn into_page_error(self, next: Option<InvoiceCursor>) -> InvoicesError {
        match self {
            Self::Mismatched { asked, answered } => InvoicesError::LookupMismatch {
                next,
                asked,
                answered,
            },
            Self::NotRunning(source) => InvoicesError::NotRunning { next, source },
            Self::Payments(source) => InvoicesError::Payments { next, source },
            Self::Shutdown(source) => InvoicesError::Shutdown { next, source },
        }
    }
}

/// Pairs each hash with the node's answer for it, refusing a count other than one each.
fn pair_answers(
    hashes: Vec<PaymentHash>,
    items: Vec<InboundPaymentBatchItem>,
) -> Result<Vec<(PaymentHash, InboundPaymentBatchItem)>, PageLookupError> {
    if hashes.len() != items.len() {
        return Err(PageLookupError::Mismatched {
            asked: hashes.len(),
            answered: items.len(),
        });
    }
    Ok(hashes.into_iter().zip(items).collect())
}

/// One listed key, in page order: already an entry, or a record that needs the node's answer.
enum PageSlot<A> {
    Entry(InvoiceEntry),
    Record(PaymentHash, InvoiceRecord, A),
}

async fn read_page_slot(
    kv: &KvStore,
    key: String,
    next: Option<&InvoiceCursor>,
) -> Result<PageSlot<()>, InvoicesError> {
    let Some(payment_hash) = parse_payment_hash_key(&key) else {
        return Ok(PageSlot::Entry(InvoiceEntry::Problem {
            created_at: None,
            error: InvoiceEntryError::InvalidKey { key },
            payment_hash: None,
        }));
    };
    Ok(match kv.invoice(payment_hash).await {
        Ok(Some(record)) => PageSlot::Record(payment_hash, record, ()),
        Ok(None) => PageSlot::Entry(InvoiceEntry::Problem {
            created_at: None,
            error: InvoiceEntryError::MissingRecord { payment_hash },
            payment_hash: Some(payment_hash),
        }),
        Err(error) => PageSlot::Entry(classify_kv_error(payment_hash, error, next)?),
    })
}

/// Gives every record its answer, if `answers` holds exactly one per record, in order.
fn answer_slots(
    slots: Vec<PageSlot<()>>,
    answers: Vec<(PaymentHash, InboundPaymentBatchItem)>,
) -> Option<Vec<PageSlot<InboundPaymentBatchItem>>> {
    let mut answers = answers.into_iter();
    let answered = slots
        .into_iter()
        .map(|slot| match slot {
            PageSlot::Entry(entry) => Some(PageSlot::Entry(entry)),
            PageSlot::Record(payment_hash, record, ()) => answers
                .next()
                .filter(|(hash, _)| *hash == payment_hash)
                .map(|(_, item)| PageSlot::Record(payment_hash, record, item)),
        })
        .collect::<Option<Vec<_>>>()?;
    answers.next().is_none().then_some(answered)
}

/// The entry for a record the node answered with `item`; fails only if `now` is needed and does.
fn answered_entry(
    payment_hash: PaymentHash,
    InvoiceRecord {
        bolt11,
        raw,
        failure,
    }: InvoiceRecord,
    item: InboundPaymentBatchItem,
    now: impl FnOnce() -> Result<Duration, SystemTimeError>,
) -> Result<InvoiceEntry, SystemTimeError> {
    let created_at = bolt11.duration_since_epoch();
    let problem = |error| InvoiceEntry::Problem {
        created_at: Some(created_at),
        error,
        payment_hash: Some(payment_hash),
    };
    let lookup = match item {
        InboundPaymentBatchItem::CorruptRecord => {
            return Ok(problem(InvoiceEntryError::CorruptPaymentRecord {
                payment_hash,
                source: NodeError::CorruptPaymentRecord,
            }));
        }
        InboundPaymentBatchItem::Lookup(lookup) => lookup,
    };
    Ok(match state_from_lookup(&bolt11, now, lookup) {
        Err(LookupStateError::ClaimInProgress) => {
            problem(InvoiceEntryError::ClaimInProgress { payment_hash })
        }
        Err(LookupStateError::Unrecorded) => {
            problem(InvoiceEntryError::Unrecorded { payment_hash })
        }
        Ok(core_state) => InvoiceEntry::Invoice {
            created_at,
            invoice: Invoice::from_raw(bolt11, raw, InvoiceState::new(core_state?, failure)),
        },
    })
}

fn warn_entry_problem(error: &InvoiceEntryError) {
    log::warn!(
        "invoice list entry problem: {}",
        tender_core::report::causes(error)
    );
}

async fn invoices_page_with<F>(
    kv: &KvStore,
    cursor: Option<InvoiceCursor>,
    now: impl FnOnce() -> Result<Duration, SystemTimeError>,
    lookup_batch: impl FnOnce(Vec<PaymentHash>) -> F,
) -> Result<InvoicePage, InvoicesError>
where
    F: Future<Output = Result<Vec<(PaymentHash, InboundPaymentBatchItem)>, PageLookupError>>,
{
    let page_token = match cursor.as_ref() {
        None => None,
        Some(cursor) => {
            let text = String::from_utf8(cursor.as_bytes().to_vec()).map_err(|source| {
                InvoicesError::InvalidCursor {
                    cursor: cursor.clone(),
                    source: InvalidCursorCause::NotUtf8(source),
                }
            })?;
            Some(PageToken::new(text))
        }
    };
    let response = match kv
        .list_page(kv::PRIMARY, kv::INVOICES_SECONDARY, page_token)
        .await
    {
        Ok(response) => response,
        Err(source) => {
            if source.kind() == io::ErrorKind::InvalidInput
                && let Some(cursor) = cursor
            {
                return Err(InvoicesError::InvalidCursor {
                    cursor,
                    source: InvalidCursorCause::Rejected(source.into()),
                });
            }
            return Err(InvoicesError::List {
                source: kv::kv_io(
                    KvOperation::List {
                        primary: kv::PRIMARY.to_string(),
                        secondary: kv::INVOICES_SECONDARY.to_string(),
                    },
                    source,
                ),
            });
        }
    };
    let next = response.next_page_token.and_then(|token| {
        match InvoiceCursor::new(token.as_str().as_bytes().to_vec()) {
            Ok(cursor) => Some(cursor),
            Err(error) => {
                log::warn!(
                    "dropping empty page token from store listing {}/{}: {}",
                    kv::PRIMARY,
                    kv::INVOICES_SECONDARY,
                    tender_core::report::causes(&error)
                );
                None
            }
        }
    });
    let mut slots = Vec::with_capacity(response.keys.len());
    for key in response.keys {
        slots.push(read_page_slot(kv, key, next.as_ref()).await?);
    }
    let hashes: Vec<PaymentHash> = slots
        .iter()
        .filter_map(|slot| match slot {
            PageSlot::Entry(_) => None,
            PageSlot::Record(payment_hash, ..) => Some(*payment_hash),
        })
        .collect();
    let asked = hashes.len();
    let answers = if hashes.is_empty() {
        Vec::new()
    } else {
        lookup_batch(hashes)
            .await
            .map_err(|error| error.into_page_error(next.clone()))?
    };
    let answered = answers.len();
    let slots = answer_slots(slots, answers).ok_or_else(|| {
        PageLookupError::Mismatched { asked, answered }.into_page_error(next.clone())
    })?;
    let now = LazyCell::new(now);
    let entries = slots
        .into_iter()
        .map(|slot| {
            let entry = match slot {
                PageSlot::Entry(entry) => entry,
                PageSlot::Record(payment_hash, record, item) => {
                    answered_entry(payment_hash, record, item, || now.clone())?
                }
            };
            if let InvoiceEntry::Problem { ref error, .. } = entry {
                warn_entry_problem(error);
            }
            Ok(entry)
        })
        .collect::<Result<Vec<_>, _>>()
        .map_err(|source| InvoicesError::Clock {
            next: next.clone(),
            source,
        })?;
    Ok(InvoicePage { entries, next })
}

impl Wallet {
    /// The invoice for `payment_hash` the wallet made, as it is now; `None` if it made none.
    ///
    /// # Errors
    ///
    /// Its record cannot be read or decoded, a payment to it is being claimed, the node's
    /// payments cannot be read or record a claim with no amount, or the runtime shuts down.
    pub async fn invoice(
        &self,
        payment_hash: PaymentHash,
    ) -> Result<Option<Invoice>, InvoiceError> {
        let Some(InvoiceRecord {
            bolt11,
            raw,
            failure,
        }) = self
            .kv
            .invoice(payment_hash)
            .await
            .map_err(InvoiceError::Kv)?
        else {
            return Ok(None);
        };
        let (bolt11, core_state) = self
            .blocking(move |node| {
                let core_state = state_of(node, &bolt11);
                (bolt11, core_state)
            })
            .await
            .map_err(|source| InvoiceError::Shutdown {
                payment_hash,
                source,
            })?;
        Ok(Some(Invoice::from_raw(
            bolt11,
            raw,
            InvoiceState::new(core_state?, failure),
        )))
    }

    /// One page of invoices the wallet made, newest first by creation order.
    ///
    /// # Errors
    ///
    /// The cursor is invalid or rejected by the store, key listing fails, or a store/node/clock
    /// failure prevents serving the page.
    pub async fn invoices(
        &self,
        cursor: Option<InvoiceCursor>,
    ) -> Result<InvoicePage, InvoicesError> {
        invoices_page_with(&self.kv, cursor, unix_now, |hashes| async move {
            self.blocking(move |node| {
                let items = node
                    .inbound_payments_by_hash(&hashes)
                    .map_err(PageLookupError::node)?;
                pair_answers(hashes, items)
            })
            .await
            .map_err(PageLookupError::Shutdown)?
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::future::Future;
    use std::sync::{Arc, Mutex};

    use tender_ldk_engine::bitcoin::secp256k1::{Secp256k1, SecretKey};
    use tender_ldk_engine::lightning::io;
    use tender_ldk_engine::lightning::ln::channelmanager::PaymentId;
    use tender_ldk_engine::lightning::util::persist::{
        KVStoreSync, PageToken, PaginatedKVStoreSync, PaginatedKVStoreSyncWrapper,
        PaginatedListResponse,
    };
    use tender_ldk_engine::lightning_invoice::{Currency, InvoiceBuilder};
    use tender_ldk_engine::lightning_types::payment::PaymentSecret;
    use tender_ldk_engine::payment::{
        PaymentDetails, PaymentDirection, PaymentKind, PaymentStatus,
    };

    use super::*;
    use crate::kv::{
        self, INVOICES_SECONDARY, OPEN_INVOICES_SECONDARY, PRIMARY, RecordDecodeError,
        payment_hash_key,
    };

    const OVERCHARGED: FailedBack = FailedBack::Overcharged {
        withheld: tender_core::amount::Msat(2_000_000),
        quoted: tender_core::amount::Msat(1_000_000),
    };

    #[derive(Clone, Debug, Eq, PartialEq)]
    enum Op {
        Remove(String, String),
        Write(String, String),
    }

    #[derive(Default)]
    struct TracingStore {
        entries: Mutex<BTreeMap<[String; 3], Vec<u8>>>,
        ops: Mutex<Vec<Op>>,
        fail_read: Mutex<Option<(String, String)>>,
        fail_remove: Mutex<Option<(String, String)>>,
        fail_list: Mutex<bool>,
    }

    impl TracingStore {
        fn ops(&self) -> Vec<Op> {
            self.ops.lock().unwrap().clone()
        }

        fn clear_ops(&self) {
            self.ops.lock().unwrap().clear();
        }
    }

    impl KVStoreSync for TracingStore {
        fn read(&self, primary: &str, secondary: &str, key: &str) -> io::Result<Vec<u8>> {
            if self
                .fail_read
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|(s, k)| s == secondary && k == key)
            {
                return Err(io::Error::new(io::ErrorKind::Other, "injected read error"));
            }
            self.entries
                .lock()
                .unwrap()
                .get(&[primary.into(), secondary.into(), key.into()])
                .cloned()
                .ok_or_else(|| io::ErrorKind::NotFound.into())
        }

        fn write(&self, primary: &str, secondary: &str, key: &str, buf: Vec<u8>) -> io::Result<()> {
            self.ops
                .lock()
                .unwrap()
                .push(Op::Write(secondary.to_string(), key.to_string()));
            self.entries
                .lock()
                .unwrap()
                .insert([primary.into(), secondary.into(), key.into()], buf);
            Ok(())
        }

        fn remove(&self, primary: &str, secondary: &str, key: &str, _lazy: bool) -> io::Result<()> {
            if self
                .fail_remove
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|(s, k)| s == secondary && k == key)
            {
                return Err(io::Error::new(
                    io::ErrorKind::Other,
                    "injected remove error",
                ));
            }
            self.ops
                .lock()
                .unwrap()
                .push(Op::Remove(secondary.to_string(), key.to_string()));
            self.entries
                .lock()
                .unwrap()
                .remove(&[primary.into(), secondary.into(), key.into()]);
            Ok(())
        }

        fn list(&self, primary: &str, secondary: &str) -> io::Result<Vec<String>> {
            if *self.fail_list.lock().unwrap() {
                return Err(io::Error::new(io::ErrorKind::Other, "injected list error"));
            }
            Ok(self
                .entries
                .lock()
                .unwrap()
                .keys()
                .filter(|[p, s, _]| p == primary && s == secondary)
                .map(|[_, _, key]| key.clone())
                .collect())
        }
    }

    impl PaginatedKVStoreSync for TracingStore {
        fn list_paginated(
            &self,
            primary: &str,
            secondary: &str,
            _page_token: Option<PageToken>,
        ) -> io::Result<PaginatedListResponse> {
            Ok(PaginatedListResponse {
                keys: self.list(primary, secondary)?,
                next_page_token: None,
            })
        }
    }

    impl tender_ldk_engine::io::BatchKVStoreSync for TracingStore {
        fn write_batch(&self, ops: Vec<tender_ldk_engine::io::BatchOp>) -> io::Result<()> {
            let fail_remove = self.fail_remove.lock().unwrap().clone();
            for op in &ops {
                if let tender_ldk_engine::io::BatchOp::Remove {
                    secondary_namespace,
                    key,
                    ..
                } = op
                    && fail_remove
                        .as_ref()
                        .is_some_and(|(s, k)| s == secondary_namespace && k == key)
                {
                    return Err(io::Error::new(
                        io::ErrorKind::Other,
                        "injected remove error",
                    ));
                }
            }
            let mut entries = self.entries.lock().unwrap();
            let mut logged = self.ops.lock().unwrap();
            for op in ops {
                match op {
                    tender_ldk_engine::io::BatchOp::Put {
                        primary_namespace,
                        secondary_namespace,
                        key,
                        buf,
                    } => {
                        logged.push(Op::Write(secondary_namespace.clone(), key.clone()));
                        entries.insert([primary_namespace, secondary_namespace, key], buf);
                    }
                    tender_ldk_engine::io::BatchOp::Remove {
                        primary_namespace,
                        secondary_namespace,
                        key,
                    } => {
                        logged.push(Op::Remove(secondary_namespace.clone(), key.clone()));
                        entries.remove(&[primary_namespace, secondary_namespace, key]);
                    }
                }
            }
            Ok(())
        }
    }

    fn kv_with(store: Arc<TracingStore>) -> KvStore {
        KvStore::from_store(PaginatedKVStoreSyncWrapper(store))
    }

    fn block_on<F: Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(future)
    }

    fn invoice() -> Bolt11Invoice {
        let secp = Secp256k1::new();
        let key = SecretKey::from_slice(&[0x42; 32]).unwrap();
        InvoiceBuilder::new(Currency::Regtest)
            .description("rent\nMay".to_string())
            .payment_hash(PaymentHash([7; 32]))
            .payment_secret(PaymentSecret([8; 32]))
            .current_timestamp()
            .min_final_cltv_expiry_delta(144)
            .build_signed(|hash| secp.sign_ecdsa_recoverable(hash, &key))
            .unwrap()
    }

    fn invoice_at(hash: PaymentHash, timestamp: SystemTime) -> Bolt11Invoice {
        let secp = Secp256k1::new();
        let key = SecretKey::from_slice(&[0x42; 32]).unwrap();
        InvoiceBuilder::new(Currency::Regtest)
            .description("batched".to_string())
            .payment_hash(hash)
            .payment_secret(PaymentSecret([8; 32]))
            .timestamp(timestamp)
            .expiry_time(Duration::from_secs(3_600))
            .min_final_cltv_expiry_delta(144)
            .build_signed(|digest| secp.sign_ecdsa_recoverable(digest, &key))
            .unwrap()
    }

    fn claimed_detail(id: PaymentId, hash: PaymentHash) -> PaymentDetails {
        PaymentDetails {
            id,
            kind: PaymentKind::Bolt11 {
                hash,
                preimage: None,
                secret: None,
                counterparty_skimmed_fee_msat: None,
            },
            amount_msat: Some(50_000_000),
            fee_paid_msat: None,
            direction: PaymentDirection::Inbound,
            status: PaymentStatus::Succeeded,
            latest_update_timestamp: 0,
        }
    }

    #[test]
    fn creating_an_invoice_writes_open_invoices_before_invoices() {
        let store = Arc::new(TracingStore::default());
        let kv = kv_with(Arc::clone(&store));
        let bolt11 = invoice();
        let hash = bolt11.payment_hash();
        let key = payment_hash_key(hash);
        let expected_deadline = bolt11.expires_at().and_then(deadline).unwrap();

        assert_eq!(
            block_on(record(&kv, &bolt11, Capacity::Existing)).unwrap(),
            Some(expected_deadline)
        );
        assert_eq!(
            store.ops(),
            vec![
                Op::Write(OPEN_INVOICES_SECONDARY.to_string(), key.clone()),
                Op::Write(INVOICES_SECONDARY.to_string(), key),
            ]
        );
        assert_eq!(
            block_on(kv.read_open_invoice(hash)).unwrap(),
            Some(OpenInvoice {
                deadline: expected_deadline,
                capacity: Capacity::Existing,
            })
        );
        assert_eq!(
            block_on(kv.invoice(hash)).unwrap(),
            Some(InvoiceRecord {
                raw: bolt11.to_string(),
                bolt11,
                failure: None,
            })
        );
    }

    #[test]
    fn an_invoice_keeps_its_description_as_it_was_given() {
        let bolt11 = invoice();
        let inv = Invoice::new(bolt11, InvoiceState::Open { failure: None });
        assert_eq!(inv.description(), "rent\nMay");
    }

    #[test]
    fn only_a_bought_unpaid_invoice_short_of_its_expiry_is_bought_and_open() {
        let kv = KvStore::in_memory();
        let now = Duration::from_secs(1_700_000_000);
        let open = |now| block_on(bought_open(&kv, now)).unwrap();
        let bolt11 = invoice_at(PaymentHash([1; 32]), UNIX_EPOCH + now);
        let expires_at = bolt11.expires_at().unwrap();
        assert!(!open(now));

        block_on(record(&kv, &bolt11, Capacity::Existing)).unwrap();
        assert!(!open(now));
        block_on(record(&kv, &bolt11, Capacity::Bought)).unwrap();
        assert!(open(now));
        assert!(open(expires_at));
        assert!(!open(expires_at + Duration::from_secs(1)));

        block_on(change(&kv, bolt11.payment_hash(), Change::Received)).unwrap();
        assert!(!open(now));
    }

    #[test]
    fn an_undecodable_open_invoice_hides_no_bought_one() {
        let kv = KvStore::in_memory();
        let now = Duration::from_secs(1_700_000_000);
        let newer = [&[3][..], &(now.as_secs() * 2).to_be_bytes()].concat();
        block_on(kv.write(
            PRIMARY,
            OPEN_INVOICES_SECONDARY,
            &payment_hash_key(PaymentHash([0; 32])),
            newer,
        ))
        .unwrap();
        assert!(!block_on(bought_open(&kv, now)).unwrap());
        let bolt11 = invoice_at(PaymentHash([1; 32]), UNIX_EPOCH + now);
        block_on(record(&kv, &bolt11, Capacity::Bought)).unwrap();
        assert!(block_on(bought_open(&kv, now)).unwrap());
    }

    #[test]
    fn payment_received_clears_failure_before_removing_open_invoice_and_is_idempotent() {
        let store = Arc::new(TracingStore::default());
        let kv = kv_with(Arc::clone(&store));
        let bolt11 = invoice();
        let hash = bolt11.payment_hash();
        let key = payment_hash_key(hash);

        block_on(record(&kv, &bolt11, Capacity::Existing)).unwrap();
        block_on(change(&kv, hash, Change::FailedBack(OVERCHARGED))).unwrap();
        assert_eq!(
            block_on(kv.invoice(hash)).unwrap().unwrap().failure,
            Some(OVERCHARGED)
        );

        store.clear_ops();
        block_on(change(&kv, hash, Change::Received)).unwrap();
        assert_eq!(
            store.ops(),
            vec![
                Op::Write(INVOICES_SECONDARY.to_string(), key.clone()),
                Op::Remove(OPEN_INVOICES_SECONDARY.to_string(), key.clone()),
            ]
        );
        assert_eq!(block_on(kv.invoice(hash)).unwrap().unwrap().failure, None);
        assert_eq!(block_on(kv.read_open_invoice(hash)).unwrap(), None);

        store.clear_ops();
        block_on(change(&kv, hash, Change::Received)).unwrap();
        assert_eq!(
            store.ops(),
            vec![Op::Remove(OPEN_INVOICES_SECONDARY.to_string(), key)]
        );
    }

    #[test]
    fn a_failure_is_recorded_over_the_one_held_and_a_repeat_writes_nothing() {
        let other = FailedBack::Refused(crate::wait::Refusal::Other);
        let update = Change::FailedBack(OVERCHARGED);
        assert_eq!(rewrite(None, update), Rewrite::Record(OVERCHARGED));
        assert_eq!(rewrite(Some(other), update), Rewrite::Record(OVERCHARGED));
        assert_eq!(rewrite(Some(OVERCHARGED), update), Rewrite::Keep);
    }

    #[test]
    fn a_received_payment_drops_a_recorded_failure_and_writes_nothing_else() {
        assert_eq!(rewrite(Some(OVERCHARGED), Change::Received), Rewrite::Clear);
        assert_eq!(rewrite(None, Change::Received), Rewrite::Keep);
    }

    #[test]
    fn a_change_to_a_missing_or_corrupt_invoice_leaves_both_namespaces_untouched() {
        let store = Arc::new(TracingStore::default());
        let kv = kv_with(Arc::clone(&store));
        let missing = PaymentHash([9; 32]);
        block_on(change(&kv, missing, Change::FailedBack(OVERCHARGED))).unwrap();
        assert_eq!(store.ops(), []);

        let corrupt = PaymentHash([10; 32]);
        let key = payment_hash_key(corrupt);
        let raw_bad = vec![2_u8, 0, 1, 2];
        store
            .write(PRIMARY, INVOICES_SECONDARY, &key, raw_bad.clone())
            .unwrap();
        block_on(kv.write_open_invoice(corrupt, Duration::from_secs(100), Capacity::Existing))
            .unwrap();
        store.clear_ops();

        block_on(change(&kv, corrupt, Change::FailedBack(OVERCHARGED))).unwrap();
        block_on(change(&kv, corrupt, Change::Received)).unwrap();
        assert_eq!(store.ops(), []);
        assert_eq!(
            store.read(PRIMARY, INVOICES_SECONDARY, &key).unwrap(),
            raw_bad
        );
        assert_eq!(
            block_on(kv.read_open_invoice(corrupt)).unwrap(),
            Some(OpenInvoice {
                deadline: Duration::from_secs(100),
                capacity: Capacity::Existing,
            })
        );
    }

    #[test]
    fn a_failure_shows_only_while_its_invoice_is_open() {
        let paid = Paid {
            received: tender_core::amount::Msat(1_000),
            withheld: tender_core::amount::Msat(0),
        };
        assert_eq!(
            InvoiceState::new(CoreState::Open, Some(OVERCHARGED)),
            InvoiceState::Open {
                failure: Some(OVERCHARGED)
            }
        );
        assert_eq!(
            InvoiceState::new(CoreState::Expired, Some(OVERCHARGED)),
            InvoiceState::Expired
        );
        assert_eq!(
            InvoiceState::new(CoreState::Paid(paid), Some(OVERCHARGED)),
            InvoiceState::Paid(paid)
        );
    }

    #[test]
    fn each_invoice_error_reports_its_kind() {
        let hash = PaymentHash([7; 32]);
        let before_epoch = UNIX_EPOCH
            .duration_since(UNIX_EPOCH + Duration::from_secs(1))
            .unwrap_err();
        let cases = [
            (
                InvoiceError::ClaimInProgress { payment_hash: hash },
                ErrorKind::Transient,
            ),
            (
                InvoiceError::Clock {
                    payment_hash: hash,
                    source: before_epoch,
                },
                ErrorKind::Internal,
            ),
            (
                InvoiceError::Kv(KvError::CorruptRecord {
                    secondary: INVOICES_SECONDARY.to_string(),
                    key: payment_hash_key(hash),
                    source: RecordDecodeError::UnsupportedVersion { found: 2, known: 1 },
                }),
                ErrorKind::Internal,
            ),
            (
                InvoiceError::NotRunning {
                    payment_hash: hash,
                    source: NodeError::NotRunning,
                },
                ErrorKind::Transient,
            ),
            (
                InvoiceError::Payments {
                    payment_hash: hash,
                    source: NodeError::PersistenceFailed,
                },
                ErrorKind::Internal,
            ),
            (
                InvoiceError::Shutdown {
                    payment_hash: hash,
                    source: crate::cancelled(),
                },
                ErrorKind::Transient,
            ),
            (
                InvoiceError::Unrecorded { payment_hash: hash },
                ErrorKind::Internal,
            ),
        ];
        for (error, expected) in cases {
            assert_eq!(error.kind(), expected, "{error}");
        }
    }

    #[test]
    fn claim_in_progress_is_transient_and_never_expired() {
        let now = Duration::from_hours(500_000);
        let past_ts = UNIX_EPOCH + now - Duration::from_hours(10);
        let bolt11 = invoice_at(PaymentHash([1; 32]), past_ts);
        let err = state_of_with(
            &bolt11,
            || Ok(now),
            |_| Ok(InboundPaymentLookup::ClaimInProgress { payment_id: None }),
        )
        .unwrap_err();
        assert!(matches!(
            err,
            InvoiceError::ClaimInProgress { payment_hash } if payment_hash == bolt11.payment_hash()
        ));
        assert_eq!(err.kind(), ErrorKind::Transient);
    }

    #[test]
    fn invoice_as_str_matches_stored_bolt11_text() {
        let bolt11 = invoice();
        let raw = bolt11.to_string();
        let from_new = Invoice::new(bolt11.clone(), InvoiceState::Open { failure: None });
        let from_raw = Invoice::from_raw(bolt11, raw.clone(), InvoiceState::Open { failure: None });
        assert_eq!(from_new.as_str(), raw);
        assert_eq!(from_raw.as_str(), raw);
        assert_eq!(from_new, from_raw);
    }

    #[test]
    fn a_forged_signature_with_a_valid_checksum_is_refused_and_skipped() {
        let store = Arc::new(TracingStore::default());
        let kv = kv_with(Arc::clone(&store));
        let secp = Secp256k1::new();
        let signer_key = SecretKey::from_slice(&[0x42; 32]).unwrap();
        let other_key = SecretKey::from_slice(&[0x43; 32]).unwrap();
        let other_pubkey = other_key.public_key(&secp);

        let now = Duration::from_hours(500_000);
        let future_ts = UNIX_EPOCH + now;
        let forged_hash = PaymentHash([0xaa; 32]);
        let forged_raw = InvoiceBuilder::new(Currency::Regtest)
            .description("forged".to_string())
            .payment_hash(forged_hash)
            .payment_secret(PaymentSecret([8; 32]))
            .payee_pub_key(other_pubkey)
            .timestamp(future_ts)
            .expiry_time(Duration::from_hours(1))
            .min_final_cltv_expiry_delta(144)
            .build_raw()
            .unwrap()
            .sign::<_, ()>(|digest| Ok(secp.sign_ecdsa_recoverable(digest, &signer_key)))
            .unwrap()
            .to_string();
        let forged_key = payment_hash_key(forged_hash);
        let encoded_forged = kv::encode_invoice_record(&forged_raw, None);
        store
            .write(
                PRIMARY,
                INVOICES_SECONDARY,
                &forged_key,
                encoded_forged.clone(),
            )
            .unwrap();
        block_on(kv.write_open_invoice(
            forged_hash,
            now + Duration::from_hours(5),
            Capacity::Existing,
        ))
        .unwrap();

        let valid_hash = PaymentHash([0xbb; 32]);
        let valid_invoice = invoice_at(valid_hash, future_ts);
        let valid_deadline = valid_invoice.expires_at().and_then(deadline).unwrap();
        block_on(record(&kv, &valid_invoice, Capacity::Existing)).unwrap();

        assert!(matches!(
            block_on(kv.invoice(forged_hash)),
            Err(KvError::CorruptRecord {
                source: RecordDecodeError::CorruptInvoice(_),
                ..
            })
        ));
        block_on(change(&kv, forged_hash, Change::FailedBack(OVERCHARGED))).unwrap();
        assert_eq!(
            store
                .read(PRIMARY, INVOICES_SECONDARY, &forged_key)
                .unwrap(),
            encoded_forged
        );

        store.clear_ops();
        let open = block_on(repair_open_invoices_with(&kv, now, |_| {
            Ok(InboundPaymentLookup::None)
        }))
        .unwrap();
        assert_eq!(open, vec![(valid_hash, valid_deadline)]);
        assert!(
            block_on(kv.read_open_invoice(forged_hash))
                .unwrap()
                .is_some()
        );

        let outcomes = block_on(expire_due_with(
            &kv,
            &[forged_hash],
            || Ok(now + Duration::from_hours(6)),
            |_| async { Ok(Vec::new()) },
        ))
        .unwrap();
        assert_eq!(outcomes, Vec::new());
        assert!(
            block_on(kv.read_open_invoice(forged_hash))
                .unwrap()
                .is_some()
        );
        assert_eq!(store.ops(), []);
    }

    #[test]
    fn three_phase_expiry_classifies_removes_and_returns_phase3_outcomes() {
        let store = Arc::new(TracingStore::default());
        let kv = kv_with(Arc::clone(&store));
        let now = Duration::from_hours(500_000);
        let past_ts = UNIX_EPOCH + now - Duration::from_hours(6);
        let future_ts = UNIX_EPOCH + now;

        let expired = PaymentHash([1; 32]);
        let paid = PaymentHash([2; 32]);
        let in_progress = PaymentHash([3; 32]);
        let open_clock_back = PaymentHash([4; 32]);
        let missing = PaymentHash([5; 32]);
        let corrupt = PaymentHash([6; 32]);

        for (hash, ts) in [
            (expired, past_ts),
            (paid, past_ts),
            (in_progress, past_ts),
            (open_clock_back, future_ts),
        ] {
            block_on(record(&kv, &invoice_at(hash, ts), Capacity::Existing)).unwrap();
        }
        let open_deadline = invoice_at(open_clock_back, future_ts)
            .expires_at()
            .and_then(deadline)
            .unwrap();
        block_on(kv.write_open_invoice(
            missing,
            now.saturating_sub(Duration::from_hours(1)),
            Capacity::Existing,
        ))
        .unwrap();
        block_on(kv.write_open_invoice(
            corrupt,
            now.saturating_sub(Duration::from_hours(1)),
            Capacity::Existing,
        ))
        .unwrap();
        store
            .write(
                PRIMARY,
                INVOICES_SECONDARY,
                &payment_hash_key(corrupt),
                vec![2, 0xff],
            )
            .unwrap();

        let paid_detail = claimed_detail(PaymentId([20; 32]), paid);
        let due = [
            expired,
            paid,
            in_progress,
            open_clock_back,
            missing,
            corrupt,
        ];
        let outcomes = block_on(expire_due_with(
            &kv,
            &due,
            || Ok(now),
            |invoices| async move {
                Ok(invoices
                    .into_iter()
                    .map(|bolt11| {
                        let hash = bolt11.payment_hash();
                        let lookup = if hash == paid {
                            InboundPaymentLookup::Claimed {
                                details: paid_detail.clone(),
                            }
                        } else if hash == in_progress {
                            InboundPaymentLookup::ClaimInProgress {
                                payment_id: Some(PaymentId([30; 32])),
                            }
                        } else {
                            InboundPaymentLookup::None
                        };
                        (bolt11, lookup)
                    })
                    .collect())
            },
        ))
        .unwrap();

        assert_eq!(
            outcomes,
            vec![
                (expired, ExpiryOutcome::Expired),
                (
                    in_progress,
                    ExpiryOutcome::Open(now.saturating_add(WAKE_CAP))
                ),
                (open_clock_back, ExpiryOutcome::Open(open_deadline)),
            ]
        );
        for removed in [expired, paid, missing] {
            assert_eq!(block_on(kv.read_open_invoice(removed)).unwrap(), None);
        }
        for retained in [in_progress, open_clock_back, corrupt] {
            assert!(block_on(kv.read_open_invoice(retained)).unwrap().is_some());
        }
    }

    #[test]
    fn claim_in_progress_due_invoice_rearms_at_wake_cap_and_expires_after_fail_back() {
        use tender_core::invoice::Deadlines;

        let store = Arc::new(TracingStore::default());
        let kv = kv_with(Arc::clone(&store));
        let now = Duration::from_hours(500_000);
        let past_ts = UNIX_EPOCH + now - Duration::from_hours(6);
        let hash = PaymentHash([0x55; 32]);
        let bolt11 = invoice_at(hash, past_ts);
        let original_deadline = bolt11.expires_at().and_then(deadline).unwrap();
        block_on(record(&kv, &bolt11, Capacity::Existing)).unwrap();

        let mut deadlines = Deadlines::default();
        deadlines.add(hash, original_deadline);
        let due_entries = deadlines.due_with_deadlines(now);
        assert_eq!(due_entries, vec![(hash, original_deadline)]);
        let due: Vec<_> = due_entries.into_iter().map(|(h, _)| h).collect();

        let outcomes = block_on(expire_due_with(
            &kv,
            &due,
            || Ok(now),
            |invoices| async move {
                Ok(invoices
                    .into_iter()
                    .map(|inv| {
                        (
                            inv,
                            InboundPaymentLookup::ClaimInProgress {
                                payment_id: Some(PaymentId([0x56; 32])),
                            },
                        )
                    })
                    .collect())
            },
        ))
        .unwrap();
        let rearmed = now.saturating_add(WAKE_CAP);
        assert_eq!(outcomes, vec![(hash, ExpiryOutcome::Open(rearmed))]);
        assert!(block_on(kv.read_open_invoice(hash)).unwrap().is_some());
        for (h, outcome) in outcomes {
            if let ExpiryOutcome::Open(next) = outcome {
                deadlines.add(h, next);
            }
        }

        let later = rearmed + Duration::from_secs(1);
        let due_again_entries = deadlines.due_with_deadlines(later);
        assert_eq!(due_again_entries, vec![(hash, rearmed)]);
        let due_again: Vec<_> = due_again_entries.into_iter().map(|(h, _)| h).collect();
        let outcomes = block_on(expire_due_with(
            &kv,
            &due_again,
            || Ok(later),
            |invoices| async move {
                Ok(invoices
                    .into_iter()
                    .map(|inv| (inv, InboundPaymentLookup::None))
                    .collect())
            },
        ))
        .unwrap();
        assert_eq!(outcomes, vec![(hash, ExpiryOutcome::Expired)]);
        assert_eq!(block_on(kv.read_open_invoice(hash)).unwrap(), None);
    }

    #[test]
    fn phase1_error_removes_zero_keys_and_names_the_full_due_batch() {
        let store = Arc::new(TracingStore::default());
        let kv = kv_with(Arc::clone(&store));
        let now = Duration::from_hours(500_000);
        let past_ts = UNIX_EPOCH + now - Duration::from_hours(6);

        let a = PaymentHash([1; 32]);
        let b = PaymentHash([2; 32]);
        let c = PaymentHash([3; 32]);
        for hash in [a, b, c] {
            block_on(record(&kv, &invoice_at(hash, past_ts), Capacity::Existing)).unwrap();
        }
        let due = [a, b, c];

        *store.fail_read.lock().unwrap() =
            Some((INVOICES_SECONDARY.to_string(), payment_hash_key(b)));
        let err = block_on(expire_due_with(
            &kv,
            &due,
            || Ok(now),
            |_| async { Ok(Vec::new()) },
        ))
        .unwrap_err();
        *store.fail_read.lock().unwrap() = None;
        assert!(matches!(
            err,
            ExpireBatchError::Failed {
                failed,
                payment_hashes,
                source,
            } if failed == b
                && payment_hashes == due
                && matches!(*source, RecordError::Kv(KvError::Io { .. }))
        ));
        for hash in due {
            assert!(block_on(kv.read_open_invoice(hash)).unwrap().is_some());
        }

        let err = block_on(expire_due_with(
            &kv,
            &due,
            || Ok(now),
            |_| async {
                Err(BatchLookupError::Payments {
                    failed: b,
                    source: NodeError::PersistenceFailed,
                })
            },
        ))
        .unwrap_err();
        assert!(matches!(
            err,
            ExpireBatchError::Failed {
                failed,
                payment_hashes,
                source,
            } if failed == b
                && payment_hashes == due
                && matches!(*source, RecordError::Payments(NodeError::PersistenceFailed))
        ));
        for hash in due {
            assert!(block_on(kv.read_open_invoice(hash)).unwrap().is_some());
        }

        let join_err = crate::cancelled();
        let err = block_on(expire_due_with(
            &kv,
            &due,
            || Ok(now),
            |_| async move { Err(BatchLookupError::Unfinished(join_err)) },
        ))
        .unwrap_err();
        assert!(matches!(
            err,
            ExpireBatchError::Unfinished { payment_hashes, .. } if payment_hashes == due
        ));
        for hash in due {
            assert!(block_on(kv.read_open_invoice(hash)).unwrap().is_some());
        }

        let before_epoch = UNIX_EPOCH
            .duration_since(UNIX_EPOCH + Duration::from_secs(1))
            .unwrap_err();
        let err = block_on(expire_due_with(
            &kv,
            &due,
            || Err(before_epoch),
            |invoices| async move {
                Ok(invoices
                    .into_iter()
                    .map(|bolt11| (bolt11, InboundPaymentLookup::None))
                    .collect())
            },
        ))
        .unwrap_err();
        assert!(matches!(err, ExpireBatchError::Clock(_)));
        for hash in due {
            assert!(block_on(kv.read_open_invoice(hash)).unwrap().is_some());
        }
    }

    #[test]
    fn phase2_mid_batch_removal_error_stops_immediately_and_returns_zero_phase3_outcomes() {
        let store = Arc::new(TracingStore::default());
        let kv = kv_with(Arc::clone(&store));
        let now = Duration::from_hours(500_000);
        let past_ts = UNIX_EPOCH + now - Duration::from_hours(6);

        let a = PaymentHash([1; 32]);
        let b = PaymentHash([2; 32]);
        let c = PaymentHash([3; 32]);
        for hash in [a, b, c] {
            block_on(record(&kv, &invoice_at(hash, past_ts), Capacity::Existing)).unwrap();
        }
        *store.fail_remove.lock().unwrap() =
            Some((OPEN_INVOICES_SECONDARY.to_string(), payment_hash_key(b)));

        let err = block_on(expire_due_with(
            &kv,
            &[a, b, c],
            || Ok(now),
            |invoices| async move {
                Ok(invoices
                    .into_iter()
                    .map(|bolt11| (bolt11, InboundPaymentLookup::None))
                    .collect())
            },
        ))
        .unwrap_err();
        *store.fail_remove.lock().unwrap() = None;

        assert!(matches!(
            err,
            ExpireBatchError::Failed {
                failed,
                payment_hashes,
                source,
            } if failed == a
                && payment_hashes == vec![a, b, c]
                && matches!(*source, RecordError::Kv(KvError::Io { .. }))
        ));
        assert!(block_on(kv.read_open_invoice(a)).unwrap().is_some());
        assert!(block_on(kv.read_open_invoice(b)).unwrap().is_some());
        assert!(block_on(kv.read_open_invoice(c)).unwrap().is_some());
    }

    #[test]
    fn startup_repair_heals_orphans_claimed_and_expired_while_retaining_corrupt_in_progress_and_open()
     {
        let store = Arc::new(TracingStore::default());
        let kv = kv_with(Arc::clone(&store));
        let now = Duration::from_hours(500_000);
        let past_ts = UNIX_EPOCH + now - Duration::from_hours(6);
        let future_ts = UNIX_EPOCH + now;

        let orphan = PaymentHash([1; 32]);
        let claimed = PaymentHash([2; 32]);
        let expired = PaymentHash([3; 32]);
        let in_progress = PaymentHash([4; 32]);
        let open = PaymentHash([5; 32]);
        let corrupt_invoice = PaymentHash([6; 32]);
        let corrupt_open = PaymentHash([7; 32]);

        block_on(kv.write_open_invoice(orphan, now + Duration::from_hours(1), Capacity::Existing))
            .unwrap();

        for (hash, ts) in [
            (claimed, future_ts),
            (expired, past_ts),
            (in_progress, past_ts),
            (open, future_ts),
        ] {
            block_on(record(&kv, &invoice_at(hash, ts), Capacity::Existing)).unwrap();
        }
        let in_progress_deadline = invoice_at(in_progress, past_ts)
            .expires_at()
            .and_then(deadline)
            .unwrap();
        let open_deadline = invoice_at(open, future_ts)
            .expires_at()
            .and_then(deadline)
            .unwrap();

        let corrupt_inv_key = payment_hash_key(corrupt_invoice);
        block_on(kv.write_open_invoice(
            corrupt_invoice,
            now.saturating_sub(Duration::from_hours(1)),
            Capacity::Existing,
        ))
        .unwrap();
        store
            .write(PRIMARY, INVOICES_SECONDARY, &corrupt_inv_key, vec![2, 9, 9])
            .unwrap();

        let corrupt_open_key = payment_hash_key(corrupt_open);
        store
            .write(
                PRIMARY,
                OPEN_INVOICES_SECONDARY,
                &corrupt_open_key,
                vec![0, 1],
            )
            .unwrap();

        let detail = claimed_detail(PaymentId([20; 32]), claimed);
        let deadlines = block_on(repair_open_invoices_with(&kv, now, |hash| {
            if *hash == claimed {
                Ok(InboundPaymentLookup::Claimed {
                    details: detail.clone(),
                })
            } else if *hash == in_progress {
                Ok(InboundPaymentLookup::ClaimInProgress {
                    payment_id: Some(PaymentId([40; 32])),
                })
            } else {
                Ok(InboundPaymentLookup::None)
            }
        }))
        .unwrap();

        assert_eq!(
            deadlines,
            vec![(in_progress, in_progress_deadline), (open, open_deadline)]
        );
        for removed in [orphan, claimed, expired] {
            assert_eq!(block_on(kv.read_open_invoice(removed)).unwrap(), None);
        }
        assert!(
            block_on(kv.read_open_invoice(in_progress))
                .unwrap()
                .is_some()
        );
        assert_eq!(
            block_on(kv.read_open_invoice(open)).unwrap(),
            Some(OpenInvoice {
                deadline: open_deadline,
                capacity: Capacity::Existing,
            })
        );
        assert!(
            block_on(kv.read_open_invoice(corrupt_invoice))
                .unwrap()
                .is_some()
        );
        assert_eq!(
            store
                .read(PRIMARY, OPEN_INVOICES_SECONDARY, &corrupt_open_key)
                .unwrap(),
            vec![0, 1]
        );
    }

    #[test]
    fn startup_repair_requeues_claim_in_progress_deadline_so_fail_back_still_expires() {
        let store = Arc::new(TracingStore::default());
        let kv = kv_with(Arc::clone(&store));
        let now = Duration::from_hours(500_000);
        let past_ts = UNIX_EPOCH + now - Duration::from_hours(6);
        let hash = PaymentHash([0x44; 32]);
        let bolt11 = invoice_at(hash, past_ts);
        let expected_deadline = bolt11.expires_at().and_then(deadline).unwrap();
        block_on(record(&kv, &bolt11, Capacity::Existing)).unwrap();

        let deadlines = block_on(repair_open_invoices_with(&kv, now, |_| {
            Ok(InboundPaymentLookup::ClaimInProgress {
                payment_id: Some(PaymentId([0x45; 32])),
            })
        }))
        .unwrap();
        assert_eq!(deadlines, vec![(hash, expected_deadline)]);
        assert_eq!(
            block_on(kv.read_open_invoice(hash)).unwrap(),
            Some(OpenInvoice {
                deadline: expected_deadline,
                capacity: Capacity::Existing,
            })
        );
    }

    #[test]
    fn expiry_and_repair_pass_over_an_undecryptable_record_and_stop_on_other_read_errors() {
        let now = Duration::from_hours(500_000);
        let past_ts = UNIX_EPOCH + now - Duration::from_hours(6);
        let hash = PaymentHash([0x46; 32]);
        for secondary in [INVOICES_SECONDARY, OPEN_INVOICES_SECONDARY] {
            for kind in [io::ErrorKind::InvalidData, io::ErrorKind::Other] {
                let (memory, healthy) = crate::onchain_sends::tests::store();
                block_on(record(
                    &healthy,
                    &invoice_at(hash, past_ts),
                    Capacity::Existing,
                ))
                .unwrap();
                let kv = crate::kv::kv_failing_reads(memory, secondary, kind);

                let repaired = block_on(repair_open_invoices_with(&kv, now, |_| {
                    Ok(InboundPaymentLookup::None)
                }));
                if kind == io::ErrorKind::InvalidData {
                    assert_eq!(repaired.unwrap(), vec![]);
                } else {
                    assert!(matches!(repaired, Err(RepairError::Kv(KvError::Io { .. }))));
                }
                assert!(block_on(healthy.read_open_invoice(hash)).unwrap().is_some());

                // Expiry reads no open_invoices entry.
                if secondary == INVOICES_SECONDARY {
                    let expired = block_on(expire_due_with(
                        &kv,
                        &[hash],
                        || Ok(now),
                        |_| async { Ok(Vec::new()) },
                    ));
                    if kind == io::ErrorKind::InvalidData {
                        assert_eq!(expired.unwrap(), vec![]);
                    } else {
                        assert!(matches!(
                            expired,
                            Err(ExpireBatchError::Failed { source, .. })
                                if matches!(*source, RecordError::Kv(KvError::Io { .. }))
                        ));
                    }
                    assert!(block_on(healthy.read_open_invoice(hash)).unwrap().is_some());
                }
            }
        }
    }

    #[test]
    fn startup_repair_fails_on_backend_or_lookup_error_without_dropping_index_entries() {
        let store = Arc::new(TracingStore::default());
        let kv = kv_with(Arc::clone(&store));
        let now = Duration::from_hours(500_000);
        let past_ts = UNIX_EPOCH + now - Duration::from_hours(6);
        let orphan = PaymentHash([1; 32]);
        let expired = PaymentHash([2; 32]);
        let failing = PaymentHash([3; 32]);
        let failing_key = payment_hash_key(failing);
        block_on(kv.write_open_invoice(orphan, now + Duration::from_hours(1), Capacity::Existing))
            .unwrap();
        block_on(record(
            &kv,
            &invoice_at(expired, past_ts),
            Capacity::Existing,
        ))
        .unwrap();
        block_on(record(
            &kv,
            &invoice_at(failing, past_ts),
            Capacity::Existing,
        ))
        .unwrap();

        *store.fail_list.lock().unwrap() = true;
        assert!(matches!(
            block_on(repair_open_invoices_with(&kv, now, |_| Ok(
                InboundPaymentLookup::None
            ))),
            Err(RepairError::Kv(KvError::Io { .. }))
        ));
        *store.fail_list.lock().unwrap() = false;

        *store.fail_read.lock().unwrap() =
            Some((INVOICES_SECONDARY.to_string(), failing_key.clone()));
        assert!(matches!(
            block_on(repair_open_invoices_with(&kv, now, |_| Ok(
                InboundPaymentLookup::None
            ))),
            Err(RepairError::Kv(KvError::Io { .. }))
        ));
        *store.fail_read.lock().unwrap() = None;

        assert!(matches!(
            block_on(repair_open_invoices_with(&kv, now, |hash| {
                if *hash == failing {
                    Err(NodeError::NotRunning)
                } else {
                    Ok(InboundPaymentLookup::None)
                }
            })),
            Err(RepairError::Payments {
                payment_hash,
                source: NodeError::NotRunning,
            }) if payment_hash == failing
        ));
        for hash in [orphan, expired, failing] {
            assert!(block_on(kv.read_open_invoice(hash)).unwrap().is_some());
        }
    }

    #[derive(Default)]
    struct PagedTestStore {
        order: Mutex<Vec<(u64, String, String, String)>>,
        entries: Mutex<BTreeMap<[String; 3], Vec<u8>>>,
        next_seq: Mutex<u64>,
        fail_read: Mutex<Option<(String, io::ErrorKind)>>,
        fail_list: Mutex<Option<io::ErrorKind>>,
        ghost_keys: Mutex<Vec<String>>,
        page_size: Mutex<usize>,
    }

    impl PagedTestStore {
        fn with_page_size(page_size: usize) -> Self {
            Self {
                page_size: Mutex::new(page_size),
                ..Self::default()
            }
        }
    }

    impl KVStoreSync for PagedTestStore {
        fn read(&self, primary: &str, secondary: &str, key: &str) -> io::Result<Vec<u8>> {
            if let Some((fail_key, kind)) = self.fail_read.lock().unwrap().as_ref()
                && fail_key == key
            {
                return Err(io::Error::new(*kind, "injected read error"));
            }
            self.entries
                .lock()
                .unwrap()
                .get(&[primary.into(), secondary.into(), key.into()])
                .cloned()
                .ok_or_else(|| io::ErrorKind::NotFound.into())
        }

        fn write(&self, primary: &str, secondary: &str, key: &str, buf: Vec<u8>) -> io::Result<()> {
            let full = [primary.into(), secondary.into(), key.into()];
            let mut entries = self.entries.lock().unwrap();
            let exists = entries.contains_key(&full);
            entries.insert(full, buf);
            if !exists {
                let mut seq = self.next_seq.lock().unwrap();
                *seq += 1;
                let id = *seq;
                self.order
                    .lock()
                    .unwrap()
                    .push((id, primary.into(), secondary.into(), key.into()));
            }
            Ok(())
        }

        fn remove(&self, primary: &str, secondary: &str, key: &str, _lazy: bool) -> io::Result<()> {
            self.entries
                .lock()
                .unwrap()
                .remove(&[primary.into(), secondary.into(), key.into()]);
            self.order
                .lock()
                .unwrap()
                .retain(|(_, p, s, k)| !(p == primary && s == secondary && k == key));
            Ok(())
        }

        fn list(&self, primary: &str, secondary: &str) -> io::Result<Vec<String>> {
            if let Some(kind) = *self.fail_list.lock().unwrap() {
                return Err(io::Error::new(kind, "injected list error"));
            }
            let mut keys: Vec<_> = self
                .order
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, p, s, _)| p == primary && s == secondary)
                .map(|(_, _, _, k)| k.clone())
                .collect();
            keys.extend(self.ghost_keys.lock().unwrap().iter().cloned());
            Ok(keys)
        }
    }

    impl PaginatedKVStoreSync for PagedTestStore {
        fn list_paginated(
            &self,
            primary: &str,
            secondary: &str,
            page_token: Option<PageToken>,
        ) -> io::Result<PaginatedListResponse> {
            if let Some(kind) = *self.fail_list.lock().unwrap() {
                return Err(io::Error::new(kind, "injected list error"));
            }
            let before = match page_token {
                None => u64::MAX,
                Some(token) => token.as_str().parse::<u64>().map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, "invalid page token")
                })?,
            };
            let mut items: Vec<(u64, String)> = self
                .order
                .lock()
                .unwrap()
                .iter()
                .filter(|(seq, p, s, _)| p == primary && s == secondary && *seq < before)
                .map(|(seq, _, _, k)| (*seq, k.clone()))
                .collect();
            items.sort_unstable_by_key(|(seq, _)| std::cmp::Reverse(*seq));
            let page_size = *self.page_size.lock().unwrap();
            let has_more = items.len() > page_size;
            items.truncate(page_size);
            let next_page_token = items
                .last()
                .filter(|_| has_more)
                .map(|(seq, _)| PageToken::new(seq.to_string()));
            let mut keys: Vec<String> = items.into_iter().map(|(_, k)| k).collect();
            if before == u64::MAX {
                keys.extend(self.ghost_keys.lock().unwrap().iter().cloned());
            }
            Ok(PaginatedListResponse {
                keys,
                next_page_token,
            })
        }
    }

    impl tender_ldk_engine::io::BatchKVStoreSync for PagedTestStore {
        fn write_batch(&self, ops: Vec<tender_ldk_engine::io::BatchOp>) -> io::Result<()> {
            let mut entries = self.entries.lock().unwrap();
            let mut seq = self.next_seq.lock().unwrap();
            let mut order = self.order.lock().unwrap();
            for op in ops {
                match op {
                    tender_ldk_engine::io::BatchOp::Put {
                        primary_namespace,
                        secondary_namespace,
                        key,
                        buf,
                    } => {
                        let full = [
                            primary_namespace.clone(),
                            secondary_namespace.clone(),
                            key.clone(),
                        ];
                        let exists = entries.contains_key(&full);
                        entries.insert(full, buf);
                        if !exists {
                            *seq += 1;
                            order.push((*seq, primary_namespace, secondary_namespace, key));
                        }
                    }
                    tender_ldk_engine::io::BatchOp::Remove {
                        primary_namespace,
                        secondary_namespace,
                        key,
                    } => {
                        entries.remove(&[
                            primary_namespace.clone(),
                            secondary_namespace.clone(),
                            key.clone(),
                        ]);
                        order.retain(|(_, p, s, k)| {
                            !(p == &primary_namespace && s == &secondary_namespace && k == &key)
                        });
                    }
                }
            }
            Ok(())
        }
    }

    fn paged_kv(store: Arc<PagedTestStore>) -> KvStore {
        KvStore::from_store(PaginatedKVStoreSyncWrapper(store))
    }

    fn hash_byte(b: u8) -> PaymentHash {
        PaymentHash([b; 32])
    }

    #[expect(clippy::unnecessary_wraps, reason = "stands in for the clock")]
    fn fixed_now() -> Result<Duration, SystemTimeError> {
        Ok(Duration::from_secs(1_795_000_000))
    }

    fn clock_before_epoch() -> Result<Duration, SystemTimeError> {
        Err(UNIX_EPOCH
            .duration_since(UNIX_EPOCH + Duration::from_secs(1))
            .unwrap_err())
    }

    fn unpaid() -> InboundPaymentBatchItem {
        InboundPaymentBatchItem::Lookup(InboundPaymentLookup::None)
    }

    fn answer(
        hashes: Vec<PaymentHash>,
        item: impl Fn(PaymentHash) -> InboundPaymentBatchItem,
    ) -> Vec<(PaymentHash, InboundPaymentBatchItem)> {
        hashes.into_iter().map(|hash| (hash, item(hash))).collect()
    }

    #[test]
    #[expect(clippy::too_many_lines, reason = "one assertion per entry error row")]
    fn invoices_page_classifies_every_entry_error_row() {
        let store = Arc::new(PagedTestStore::with_page_size(10));
        let kv = paged_kv(Arc::clone(&store));
        let ts = UNIX_EPOCH + Duration::from_secs(1_795_000_000);
        let [h_ok, h_claim, h_unrec, h_cpay, h_ckv, h_inv, h_miss] =
            [1, 2, 3, 4, 5, 6, 7].map(hash_byte);
        for h in [h_ok, h_claim, h_unrec, h_cpay, h_inv] {
            block_on(record(&kv, &invoice_at(h, ts), Capacity::Existing)).unwrap();
        }
        let corrupt_bytes = vec![0x01, 0x00, 0x00, 0x00];
        KVStoreSync::write(
            &*store,
            PRIMARY,
            INVOICES_SECONDARY,
            &payment_hash_key(h_ckv),
            corrupt_bytes.clone(),
        )
        .unwrap();
        KVStoreSync::write(
            &*store,
            PRIMARY,
            INVOICES_SECONDARY,
            "not-a-payment-hash",
            vec![1],
        )
        .unwrap();
        store
            .ghost_keys
            .lock()
            .unwrap()
            .push(payment_hash_key(h_miss));
        *store.fail_read.lock().unwrap() =
            Some((payment_hash_key(h_inv), io::ErrorKind::InvalidData));

        let calls = std::cell::Cell::new(0);
        let clock_reads = std::cell::Cell::new(0);
        let now = || {
            clock_reads.set(clock_reads.get() + 1);
            fixed_now()
        };
        let page = block_on(invoices_page_with(&kv, None, now, |hashes| {
            calls.set(calls.get() + 1);
            async move {
                Ok(answer(hashes, |h| match h {
                    x if x == h_claim => {
                        InboundPaymentBatchItem::Lookup(InboundPaymentLookup::ClaimInProgress {
                            payment_id: None,
                        })
                    }
                    x if x == h_unrec => {
                        let mut details = claimed_detail(PaymentId(h.0), h);
                        details.amount_msat = None;
                        InboundPaymentBatchItem::Lookup(InboundPaymentLookup::Claimed { details })
                    }
                    x if x == h_cpay => InboundPaymentBatchItem::CorruptRecord,
                    _ => unpaid(),
                }))
            }
        }))
        .unwrap();
        assert_eq!(calls.get(), 1);
        assert_eq!(clock_reads.get(), 1);
        assert_eq!(page.next, None);
        assert_eq!(page.entries.len(), 8);
        let by_hash = |h: PaymentHash| {
            page.entries
                .iter()
                .find(|e| match e {
                    InvoiceEntry::Invoice { invoice, .. } => invoice.bolt11().payment_hash() == h,
                    InvoiceEntry::Problem { payment_hash, .. } => *payment_hash == Some(h),
                })
                .unwrap()
        };
        assert!(
            matches!(by_hash(h_ok), InvoiceEntry::Invoice { created_at, .. } if *created_at == Duration::from_secs(1_795_000_000))
        );
        assert!(matches!(
            by_hash(h_claim),
            InvoiceEntry::Problem {
                created_at: Some(_),
                error: InvoiceEntryError::ClaimInProgress { .. },
                ..
            }
        ));
        assert!(matches!(
            by_hash(h_unrec),
            InvoiceEntry::Problem {
                created_at: Some(_),
                error: InvoiceEntryError::Unrecorded { .. },
                ..
            }
        ));
        assert!(matches!(
            by_hash(h_cpay),
            InvoiceEntry::Problem {
                created_at: Some(_),
                error: InvoiceEntryError::CorruptPaymentRecord {
                    source: NodeError::CorruptPaymentRecord,
                    ..
                },
                ..
            }
        ));
        assert!(matches!(
            by_hash(h_ckv),
            InvoiceEntry::Problem {
                created_at: None,
                error: InvoiceEntryError::CorruptRecord(KvError::CorruptRecord { .. }),
                ..
            }
        ));
        assert!(matches!(
            by_hash(h_inv),
            InvoiceEntry::Problem {
                created_at: None,
                error: InvoiceEntryError::UnreadableValue(KvError::CorruptRecord { .. }),
                ..
            }
        ));
        assert!(matches!(
            by_hash(h_miss),
            InvoiceEntry::Problem {
                created_at: None,
                error: InvoiceEntryError::MissingRecord { .. },
                ..
            }
        ));
        assert!(page.entries.iter().any(|e| matches!(e, InvoiceEntry::Problem { created_at: None, error: InvoiceEntryError::InvalidKey { key }, payment_hash: None } if key == "not-a-payment-hash")));
        assert_eq!(
            KVStoreSync::read(
                &*store,
                PRIMARY,
                INVOICES_SECONDARY,
                &payment_hash_key(h_ckv)
            )
            .unwrap(),
            corrupt_bytes
        );
    }

    #[test]
    fn invoices_page_lookup_errors_fail_the_page_with_next() {
        let store = Arc::new(PagedTestStore::with_page_size(1));
        let kv = paged_kv(Arc::clone(&store));
        let ts = UNIX_EPOCH + Duration::from_secs(1_795_000_000);
        block_on(record(
            &kv,
            &invoice_at(hash_byte(1), ts),
            Capacity::Existing,
        ))
        .unwrap();

        let fail = |error| {
            block_on(invoices_page_with(
                &kv,
                None,
                clock_before_epoch,
                |_| async { Err(error) },
            ))
            .unwrap_err()
        };
        for two_pages in [false, true] {
            if two_pages {
                block_on(record(
                    &kv,
                    &invoice_at(hash_byte(2), ts),
                    Capacity::Existing,
                ))
                .unwrap();
            }
            let errors = [
                fail(PageLookupError::node(NodeError::PersistenceFailed)),
                fail(PageLookupError::node(NodeError::NotRunning)),
                fail(PageLookupError::Shutdown(crate::cancelled())),
                block_on(invoices_page_with(
                    &kv,
                    None,
                    clock_before_epoch,
                    |hashes| async { Ok(answer(hashes, |_| unpaid())) },
                ))
                .unwrap_err(),
            ];
            assert!(
                matches!(
                    errors,
                    [
                        InvoicesError::Payments {
                            source: NodeError::PersistenceFailed,
                            ..
                        },
                        InvoicesError::NotRunning {
                            source: NodeError::NotRunning,
                            ..
                        },
                        InvoicesError::Shutdown { .. },
                        InvoicesError::Clock { .. },
                    ]
                ),
                "{errors:?}"
            );
            for error in errors {
                assert_eq!(
                    matches!(error.next(), Some(PageNext::Cursor(_))),
                    two_pages,
                    "{error:?}"
                );
                assert!(error.next().is_some(), "{error:?}");
            }
        }
    }

    #[test]
    fn invoices_page_refuses_answers_that_do_not_match_the_hashes_asked_for() {
        let kv = paged_kv(Arc::new(PagedTestStore::with_page_size(10)));
        let ts = UNIX_EPOCH + Duration::from_secs(1_795_000_000);
        for b in 1..=2_u8 {
            block_on(record(
                &kv,
                &invoice_at(hash_byte(b), ts),
                Capacity::Existing,
            ))
            .unwrap();
        }
        let (a, b) = (hash_byte(1), hash_byte(2));
        for (hashes, count) in [
            (vec![b], 1),
            (vec![b, a, a], 3),
            (vec![a, b], 2),
            (Vec::new(), 0),
        ] {
            let err = block_on(invoices_page_with(&kv, None, fixed_now, |_| async move {
                Ok(answer(hashes, |_| unpaid()))
            }))
            .unwrap_err();
            assert!(
                matches!(
                    err,
                    InvoicesError::LookupMismatch {
                        asked: 2,
                        answered,
                        ..
                    } if answered == count
                ),
                "{err:?}"
            );
            assert_eq!(err.kind(), ErrorKind::Internal);
            assert_eq!(err.next(), Some(PageNext::LastPage));
        }
    }

    #[test]
    fn a_node_answer_of_the_wrong_length_is_not_paired() {
        for items in [Vec::new(), vec![unpaid(), unpaid()]] {
            let count = items.len();
            assert!(matches!(
                pair_answers(vec![hash_byte(1)], items),
                Err(PageLookupError::Mismatched { asked: 1, answered }) if answered == count
            ));
        }
    }

    #[test]
    fn a_page_with_no_valid_record_makes_no_lookup_and_reads_no_clock() {
        let store = Arc::new(PagedTestStore::with_page_size(10));
        let kv = paged_kv(Arc::clone(&store));
        store.ghost_keys.lock().unwrap().extend([
            "not-a-payment-hash".to_string(),
            payment_hash_key(hash_byte(1)),
        ]);
        let page = block_on(invoices_page_with(
            &kv,
            None,
            || panic!("clock read"),
            |_| async { panic!("lookup made") },
        ))
        .unwrap();
        assert_eq!(page.entries.len(), 2);
    }

    #[test]
    fn a_page_whose_answers_give_no_state_reads_no_clock() {
        let kv = paged_kv(Arc::new(PagedTestStore::with_page_size(10)));
        let ts = UNIX_EPOCH + Duration::from_secs(1_795_000_000);
        for b in 1..=2_u8 {
            block_on(record(
                &kv,
                &invoice_at(hash_byte(b), ts),
                Capacity::Existing,
            ))
            .unwrap();
        }
        let page = block_on(invoices_page_with(
            &kv,
            None,
            || panic!("clock read"),
            |hashes| async { Ok(answer(hashes, |_| InboundPaymentBatchItem::CorruptRecord)) },
        ))
        .unwrap();
        assert_eq!(page.entries.len(), 2);
    }

    #[test]
    fn corrupt_record_mid_page_serves_neighbors_and_next_page_without_touching_bytes() {
        let store = Arc::new(PagedTestStore::with_page_size(3));
        let kv = paged_kv(Arc::clone(&store));
        let ts = UNIX_EPOCH + Duration::from_secs(1_795_000_000);
        let hashes: Vec<_> = (1..=5_u8).map(hash_byte).collect();
        for &h in &hashes {
            block_on(record(&kv, &invoice_at(h, ts), Capacity::Existing)).unwrap();
        }
        let corrupt_bytes = vec![0x01, 0xff, 0x00];
        KVStoreSync::write(
            &*store,
            PRIMARY,
            INVOICES_SECONDARY,
            &payment_hash_key(hashes[3]),
            corrupt_bytes.clone(),
        )
        .unwrap();

        let first = block_on(invoices_page_with(&kv, None, fixed_now, |hashes| async {
            Ok(answer(hashes, |_| unpaid()))
        }))
        .unwrap();
        assert_eq!(first.entries.len(), 3);
        assert!(matches!(first.entries[0], InvoiceEntry::Invoice { .. }));
        assert!(matches!(
            first.entries[1],
            InvoiceEntry::Problem {
                error: InvoiceEntryError::CorruptRecord(_),
                payment_hash: Some(h),
                ..
            } if h == hashes[3]
        ));
        assert!(matches!(first.entries[2], InvoiceEntry::Invoice { .. }));
        let next = first.next.expect("second page cursor");

        let second = block_on(invoices_page_with(
            &kv,
            Some(next),
            fixed_now,
            |hashes| async { Ok(answer(hashes, |_| unpaid())) },
        ))
        .unwrap();
        assert_eq!(second.entries.len(), 2);
        assert!(second.next.is_none());
        assert_eq!(
            KVStoreSync::read(
                &*store,
                PRIMARY,
                INVOICES_SECONDARY,
                &payment_hash_key(hashes[3]),
            )
            .unwrap(),
            corrupt_bytes
        );
    }

    #[test]
    fn value_io_failure_carries_next_while_list_and_cursor_errors_carry_none() {
        let store = Arc::new(PagedTestStore::with_page_size(2));
        let kv = paged_kv(Arc::clone(&store));
        let ts = UNIX_EPOCH + Duration::from_secs(1_795_000_000);
        for b in 1..=3_u8 {
            block_on(record(
                &kv,
                &invoice_at(hash_byte(b), ts),
                Capacity::Existing,
            ))
            .unwrap();
        }

        *store.fail_read.lock().unwrap() =
            Some((payment_hash_key(hash_byte(3)), io::ErrorKind::Other));
        let value_err = block_on(invoices_page_with(&kv, None, fixed_now, |hashes| async {
            Ok(answer(hashes, |_| unpaid()))
        }))
        .unwrap_err();
        assert!(matches!(value_err, InvoicesError::Kv { next: Some(_), .. }));
        assert!(matches!(value_err.next(), Some(PageNext::Cursor(_))));
        *store.fail_read.lock().unwrap() = None;

        *store.fail_list.lock().unwrap() = Some(io::ErrorKind::Other);
        let list_err = block_on(invoices_page_with(&kv, None, fixed_now, |hashes| async {
            Ok(answer(hashes, |_| unpaid()))
        }))
        .unwrap_err();
        assert!(matches!(list_err, InvoicesError::List { .. }));
        assert_eq!(list_err.next(), None);
        *store.fail_list.lock().unwrap() = None;

        let bad_cursor = InvoiceCursor::new(b"not-a-number".to_vec()).unwrap();
        let rejected = block_on(invoices_page_with(
            &kv,
            Some(bad_cursor),
            fixed_now,
            |hashes| async { Ok(answer(hashes, |_| unpaid())) },
        ))
        .unwrap_err();
        assert!(matches!(
            rejected,
            InvoicesError::InvalidCursor {
                source: InvalidCursorCause::Rejected(_),
                ..
            }
        ));
        assert_eq!(rejected.next(), None);

        let bad_utf8 = InvoiceCursor::new(vec![0xff]).unwrap();
        let non_utf8 = block_on(invoices_page_with(
            &kv,
            Some(bad_utf8),
            fixed_now,
            |hashes| async { Ok(answer(hashes, |_| unpaid())) },
        ))
        .unwrap_err();
        assert!(matches!(
            non_utf8,
            InvoicesError::InvalidCursor {
                source: InvalidCursorCause::NotUtf8(_),
                ..
            }
        ));
        assert_eq!(non_utf8.next(), None);
    }

    #[test]
    fn invoice_updates_never_remove_keys_from_invoices_namespace() {
        let store = Arc::new(TracingStore::default());
        let kv = kv_with(Arc::clone(&store));
        let ts = UNIX_EPOCH + Duration::from_secs(1_795_000_000);
        let hash = hash_byte(0x51);
        block_on(record(&kv, &invoice_at(hash, ts), Capacity::Existing)).unwrap();
        block_on(change(&kv, hash, Change::FailedBack(OVERCHARGED))).unwrap();
        block_on(change(&kv, hash, Change::Received)).unwrap();
        let removed_invoice = store
            .ops()
            .into_iter()
            .any(|op| matches!(op, Op::Remove(s, _) if s == INVOICES_SECONDARY));
        assert!(!removed_invoice);
        assert!(block_on(kv.invoice(hash)).unwrap().is_some());
    }

    #[cfg(feature = "storage-sqlite")]
    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(8))]

        #[test]
        fn sqlite_invoices_page_stable_across_writes_updates_and_reopens(
            initial in 55_u16..=110,
            added_between in 1_u16..=5,
        ) {
            use tender_ldk_engine::io::sqlite_store::{KV_TABLE_NAME, SQLITE_DB_FILE_NAME, SqliteStore};

            let dir = crate::temp_data_dir::TempDataDir::new("invoices-page-prop");
            let open = || {
                let sqlite = SqliteStore::new(
                    dir.0.as_ref().to_path_buf(),
                    Some(SQLITE_DB_FILE_NAME.to_string()),
                    Some(KV_TABLE_NAME.to_string()),
                )
                .unwrap();
                let (_, kv) = kv::SharedStore::pair(sqlite);
                kv
            };
            let hash_of = |i: u16| {
                let mut bytes = [0_u8; 32];
                bytes[..2].copy_from_slice(&i.to_be_bytes());
                PaymentHash(bytes)
            };
            let ts = UNIX_EPOCH + Duration::from_secs(1_795_000_000);

            let kv = open();
            let mut expected = Vec::new();
            for i in 0..initial {
                let h = hash_of(i);
                block_on(record(&kv, &invoice_at(h, ts), Capacity::Existing)).unwrap();
                expected.push(h);
            }
            expected.reverse();

            let mut seen = Vec::new();
            let mut cursor = None;
            let mut reopened = false;
            let mut active = kv;
            loop {
                let page = block_on(invoices_page_with(&active, cursor.clone(), fixed_now, |hashes| async { Ok(answer(hashes, |_| unpaid())) }))
                .unwrap();
                for entry in page.entries {
                    match entry {
                        InvoiceEntry::Invoice { invoice, .. } => {
                            seen.push(invoice.bolt11().payment_hash());
                        }
                        InvoiceEntry::Problem { error, .. } => {
                            panic!("unexpected entry error: {error}");
                        }
                    }
                }
                if !reopened {
                    reopened = true;
                    for j in 0..added_between {
                        block_on(record(
                            &active,
                            &invoice_at(hash_of(initial + j), ts),
                            Capacity::Existing,
                        ))
                        .unwrap();
                    }
                    block_on(change(&active, hash_of(0), Change::FailedBack(OVERCHARGED))).unwrap();
                    block_on(change(
                        &active,
                        hash_of(initial / 2),
                        Change::FailedBack(OVERCHARGED),
                    ))
                    .unwrap();
                    drop(active);
                    active = open();
                }
                match page.next {
                    Some(next) => cursor = Some(next),
                    None => break,
                }
            }

            proptest::prop_assert_eq!(seen, expected);
            let bad = InvoiceCursor::new(b"bogus".to_vec()).unwrap();
            let err = block_on(invoices_page_with(&active, Some(bad), fixed_now, |hashes| async { Ok(answer(hashes, |_| unpaid())) }))
            .unwrap_err();
            proptest::prop_assert!(
                matches!(err, InvoicesError::InvalidCursor { .. }),
                "{err:?}"
            );
        }
    }
}
