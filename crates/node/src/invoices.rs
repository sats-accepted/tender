//! Spec 01, Invoices and sends; spec 04, Key layout and schema versioning:
//! the wallet's `tender/invoices` and `tender/open_invoices` records in LDK Node's store.

use std::time::{Duration, SystemTime, SystemTimeError, UNIX_EPOCH};

use ldk_node::lightning_invoice::{Bolt11Invoice, Bolt11InvoiceDescriptionRef};
use ldk_node::lightning_types::payment::PaymentHash;
use ldk_node::payment::InboundPaymentLookup;
use ldk_node::{Node, NodeError};
use tender_core::error::ErrorKind;
use tender_core::invoice::{InvoiceState as CoreState, Paid, deadline, state};
use tokio::task::JoinError;

use crate::Wallet;
use crate::kv::{self, InvoiceRecord, KvError, KvStore, parse_payment_hash_key};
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

    /// The description as its maker gave it, which the description's `Display` would alter.
    pub fn description(&self) -> String {
        match self.bolt11.description() {
            Bolt11InvoiceDescriptionRef::Direct(description) => description.as_inner().0.clone(),
            // The wallet makes none; a hash describes nothing to show.
            Bolt11InvoiceDescriptionRef::Hash(_) => String::new(),
        }
    }
}

/// Records `invoice` in `tender/open_invoices/<h>` first, then `tender/invoices/<h>` (spec 04).
pub(crate) async fn record(
    kv: &KvStore,
    invoice: &Bolt11Invoice,
) -> Result<Option<Duration>, KvError> {
    let payment_hash = invoice.payment_hash();
    let ends = invoice.expires_at().and_then(deadline);
    if let Some(ends) = ends {
        kv.write_open_invoice(payment_hash, ends).await?;
    }
    kv.write_invoice(payment_hash, &invoice.to_string(), None)
        .await?;
    Ok(ends)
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
    let paid = match arrival_from_lookup(arrived, payment_hash) {
        LookupArrival::ClaimInProgress => {
            return Err(InvoiceError::ClaimInProgress { payment_hash });
        }
        LookupArrival::Claimed(paid) => Some(paid),
        LookupArrival::None => None,
        LookupArrival::Unrecorded => return Err(InvoiceError::Unrecorded { payment_hash }),
    };
    let now = now().map_err(|source| InvoiceError::Clock {
        payment_hash,
        source,
    })?;
    Ok(state(bolt11.expires_at(), now, paid))
}

/// The state now of the recorded invoice `bolt11`; blocking.
fn state_of(node: &Node, bolt11: &Bolt11Invoice) -> Result<CoreState, InvoiceError> {
    state_of_with(
        bolt11,
        || SystemTime::now().duration_since(UNIX_EPOCH),
        |hash| node.inbound_payment_by_hash(hash),
    )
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
}

/// Exclusive startup repair failed before the wallet could begin serving (spec 04).
#[derive(Debug, thiserror::Error)]
pub enum RepairError {
    #[error("repairing open invoices: the clock is before the Unix epoch")]
    Clock(#[source] SystemTimeError),
    #[error("acknowledging a replayed node event during startup repair")]
    EventHandled(#[source] NodeError),
    #[error(transparent)]
    Kv(KvError),
    #[error("reading the node's payments for invoice {payment_hash} during startup repair")]
    Payments {
        payment_hash: PaymentHash,
        #[source]
        source: NodeError,
    },
}

/// Records `change` in `tender/invoices/<h>`; `Received` clears failure before removing
/// `tender/open_invoices/<h>`, and undecodable records are left untouched (spec 04).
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
    match rewrite(record.failure, change) {
        Rewrite::Clear => kv.write_invoice(payment_hash, &record.raw, None).await?,
        Rewrite::Keep => {}
        Rewrite::Record(reason) => {
            kv.write_invoice(payment_hash, &record.raw, Some(reason))
                .await?;
        }
    }
    if matches!(change, Change::Received) {
        kv.remove_open_invoice(payment_hash).await?;
    }
    Ok(())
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
    for payment_hash in removals {
        kv.remove_open_invoice(payment_hash)
            .await
            .map_err(RepairError::Kv)?;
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

/// What a check of an invoice past its deadline found.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Expiry {
    /// Paid, claim in progress, or not an invoice the wallet can read: no end to raise, and
    /// nothing to watch.
    Ended,
    Expired,
    /// Still open by the clock, which may have stepped back: watch it until this deadline.
    Open(Duration),
}

/// The failure that cut an expiry batch short, naming every invoice left unresolved by it.
#[derive(Debug)]
pub(crate) struct ExpiryBatchError {
    pub(crate) payment_hashes: Vec<PaymentHash>,
    pub(crate) source: RecordError,
}

/// The outcomes resolved in a batch before any error, plus the error if part of the batch failed.
#[derive(Debug)]
pub(crate) struct BatchExpiry {
    pub(crate) outcomes: Vec<(PaymentHash, Expiry)>,
    pub(crate) error: Option<ExpiryBatchError>,
}

async fn expired_batch_with(
    kv: &KvStore,
    due: &[PaymentHash],
    now: impl FnOnce() -> Option<Duration>,
    mut lookup: impl FnMut(&PaymentHash) -> Result<InboundPaymentLookup, NodeError>,
) -> BatchExpiry {
    if due.is_empty() {
        return BatchExpiry {
            outcomes: Vec::new(),
            error: None,
        };
    }
    let now = now();
    let mut outcomes = Vec::with_capacity(due.len());
    let mut remaining = due.iter().copied();
    while let Some(payment_hash) = remaining.next() {
        let invoice = match kv.invoice(payment_hash).await {
            Err(KvError::CorruptRecord { .. }) | Ok(None) => {
                outcomes.push((payment_hash, Expiry::Ended));
                continue;
            }
            Err(source) => {
                let payment_hashes = std::iter::once(payment_hash).chain(remaining).collect();
                return BatchExpiry {
                    outcomes,
                    error: Some(ExpiryBatchError {
                        payment_hashes,
                        source: RecordError::Kv(source),
                    }),
                };
            }
            Ok(Some(record)) => record.bolt11,
        };
        let outcome = match lookup(&payment_hash) {
            Err(source) => {
                let payment_hashes = std::iter::once(payment_hash).chain(remaining).collect();
                return BatchExpiry {
                    outcomes,
                    error: Some(ExpiryBatchError {
                        payment_hashes,
                        source: RecordError::Payments(source),
                    }),
                };
            }
            Ok(found) => match arrival_from_lookup(found, payment_hash) {
                LookupArrival::ClaimInProgress
                | LookupArrival::Claimed(_)
                | LookupArrival::Unrecorded => Expiry::Ended,
                LookupArrival::None => {
                    let expires_at = invoice.expires_at();
                    now.map_or(Expiry::Ended, |now| match state(expires_at, now, None) {
                        CoreState::Expired => Expiry::Expired,
                        CoreState::Open => expires_at
                            .and_then(deadline)
                            .map_or(Expiry::Ended, Expiry::Open),
                        CoreState::Paid(_) => Expiry::Ended,
                    })
                }
            },
        };
        outcomes.push((payment_hash, outcome));
    }
    BatchExpiry {
        outcomes,
        error: None,
    }
}

/// Checks each invoice in `due` against `Node::inbound_payment_by_hash`.
pub(crate) async fn expired_batch(node: &Node, kv: &KvStore, due: &[PaymentHash]) -> BatchExpiry {
    expired_batch_with(
        kv,
        due,
        || SystemTime::now().duration_since(UNIX_EPOCH).ok(),
        |hash| node.inbound_payment_by_hash(hash),
    )
    .await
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
        let bolt11_for_state = bolt11.clone();
        let core_state = self
            .blocking(move |node| state_of(node, &bolt11_for_state))
            .await
            .map_err(|source| InvoiceError::Shutdown {
                payment_hash,
                source,
            })??;
        Ok(Some(Invoice::from_raw(
            bolt11,
            raw,
            InvoiceState::new(core_state, failure),
        )))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::future::Future;
    use std::sync::{Arc, Mutex};

    use ldk_node::bitcoin::secp256k1::{Secp256k1, SecretKey};
    use ldk_node::lightning::io;
    use ldk_node::lightning::ln::channelmanager::PaymentId;
    use ldk_node::lightning::util::persist::{
        KVStoreSync, PageToken, PaginatedKVStoreSync, PaginatedKVStoreSyncWrapper,
        PaginatedListResponse,
    };
    use ldk_node::lightning_invoice::{Currency, InvoiceBuilder};
    use ldk_node::lightning_types::payment::PaymentSecret;
    use ldk_node::payment::{PaymentDetails, PaymentDirection, PaymentKind, PaymentStatus};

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
            block_on(record(&kv, &bolt11)).unwrap(),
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
            Some(expected_deadline)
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
    fn payment_received_clears_failure_before_removing_open_invoice_and_is_idempotent() {
        let store = Arc::new(TracingStore::default());
        let kv = kv_with(Arc::clone(&store));
        let bolt11 = invoice();
        let hash = bolt11.payment_hash();
        let key = payment_hash_key(hash);

        block_on(record(&kv, &bolt11)).unwrap();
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
        block_on(kv.write_open_invoice(corrupt, Duration::from_secs(100))).unwrap();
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
            Some(Duration::from_secs(100))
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
        block_on(kv.write_open_invoice(forged_hash, now + Duration::from_hours(5))).unwrap();

        let valid_hash = PaymentHash([0xbb; 32]);
        let valid_invoice = invoice_at(valid_hash, future_ts);
        let valid_deadline = valid_invoice.expires_at().and_then(deadline).unwrap();
        block_on(record(&kv, &valid_invoice)).unwrap();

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

        let batch = block_on(expired_batch_with(
            &kv,
            &[forged_hash],
            || Some(now + Duration::from_hours(6)),
            |_| Ok(InboundPaymentLookup::None),
        ));
        assert!(batch.error.is_none());
        assert_eq!(batch.outcomes, vec![(forged_hash, Expiry::Ended)]);
        assert_eq!(store.ops(), []);
    }

    #[test]
    fn batched_expiry_uses_inbound_payment_by_hash_for_each_due_invoice() {
        let store = Arc::new(TracingStore::default());
        let kv = kv_with(Arc::clone(&store));
        let now = Duration::from_hours(500_000);
        let past_ts = UNIX_EPOCH + now - Duration::from_hours(6);
        let future_ts = UNIX_EPOCH + now;

        let expired_a = PaymentHash([1; 32]);
        let expired_b = PaymentHash([2; 32]);
        let paid = PaymentHash([3; 32]);
        let in_progress = PaymentHash([4; 32]);
        let open_clock_back = PaymentHash([5; 32]);
        let missing = PaymentHash([6; 32]);

        for (hash, ts) in [
            (expired_a, past_ts),
            (expired_b, past_ts),
            (paid, past_ts),
            (in_progress, past_ts),
            (open_clock_back, future_ts),
        ] {
            block_on(record(&kv, &invoice_at(hash, ts))).unwrap();
        }
        let open_deadline = invoice_at(open_clock_back, future_ts)
            .expires_at()
            .and_then(deadline)
            .unwrap();
        let paid_detail = claimed_detail(PaymentId([30; 32]), paid);
        let due = [
            expired_a,
            expired_b,
            paid,
            in_progress,
            open_clock_back,
            missing,
        ];
        let batch = block_on(expired_batch_with(
            &kv,
            &due,
            || Some(now),
            |hash| {
                if *hash == paid {
                    Ok(InboundPaymentLookup::Claimed {
                        details: paid_detail.clone(),
                    })
                } else if *hash == in_progress {
                    Ok(InboundPaymentLookup::ClaimInProgress {
                        payment_id: Some(PaymentId([40; 32])),
                    })
                } else {
                    Ok(InboundPaymentLookup::None)
                }
            },
        ));
        assert!(batch.error.is_none());
        assert_eq!(
            batch.outcomes,
            vec![
                (expired_a, Expiry::Expired),
                (expired_b, Expiry::Expired),
                (paid, Expiry::Ended),
                (in_progress, Expiry::Ended),
                (open_clock_back, Expiry::Open(open_deadline)),
                (missing, Expiry::Ended),
            ]
        );
    }

    #[test]
    fn batched_expiry_resolves_earlier_invoices_before_returning_a_later_error() {
        let store = Arc::new(TracingStore::default());
        let kv = kv_with(Arc::clone(&store));
        let now = Duration::from_hours(500_000);
        let past_ts = UNIX_EPOCH + now - Duration::from_hours(6);

        let earlier = PaymentHash([1; 32]);
        let failing = PaymentHash([2; 32]);
        let trailing = PaymentHash([3; 32]);
        for hash in [earlier, failing, trailing] {
            block_on(record(&kv, &invoice_at(hash, past_ts))).unwrap();
        }

        let batch = block_on(expired_batch_with(
            &kv,
            &[earlier, failing, trailing],
            || Some(now),
            |hash| {
                if *hash == failing {
                    Err(NodeError::PersistenceFailed)
                } else {
                    Ok(InboundPaymentLookup::None)
                }
            },
        ));
        assert_eq!(batch.outcomes, vec![(earlier, Expiry::Expired)]);
        let err = batch.error.unwrap();
        assert_eq!(err.payment_hashes, vec![failing, trailing]);
        assert!(matches!(
            err.source,
            RecordError::Payments(NodeError::PersistenceFailed)
        ));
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

        block_on(kv.write_open_invoice(orphan, now + Duration::from_hours(1))).unwrap();

        for (hash, ts) in [
            (claimed, future_ts),
            (expired, past_ts),
            (in_progress, past_ts),
            (open, future_ts),
        ] {
            block_on(record(&kv, &invoice_at(hash, ts))).unwrap();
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
        block_on(
            kv.write_open_invoice(corrupt_invoice, now.saturating_sub(Duration::from_hours(1))),
        )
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
            Some(open_deadline)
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
        block_on(record(&kv, &bolt11)).unwrap();

        let deadlines = block_on(repair_open_invoices_with(&kv, now, |_| {
            Ok(InboundPaymentLookup::ClaimInProgress {
                payment_id: Some(PaymentId([0x45; 32])),
            })
        }))
        .unwrap();
        assert_eq!(deadlines, vec![(hash, expected_deadline)]);
        assert_eq!(
            block_on(kv.read_open_invoice(hash)).unwrap(),
            Some(expected_deadline)
        );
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
        block_on(kv.write_open_invoice(orphan, now + Duration::from_hours(1))).unwrap();
        block_on(record(&kv, &invoice_at(expired, past_ts))).unwrap();
        block_on(record(&kv, &invoice_at(failing, past_ts))).unwrap();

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
}
