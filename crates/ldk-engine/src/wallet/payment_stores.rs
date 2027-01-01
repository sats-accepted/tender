// This file is Copyright its original authors, visible in version control history.
//
// This file is licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. You may not use this file except in
// accordance with one or both of these licenses.

//! The wallet's payment stores behind one API, so that every write the wallet makes to them
//! happens under the lock that keeps a payment record and its tracker entry consistent.

use std::ops::Deref;
use std::sync::Arc;

use bitcoin::Txid;
use lightning::ln::channelmanager::PaymentId;

use crate::data_store::{
    DataStoreReadError, DataStoreWriteGuard, KeepAllEntries, KeepLeastRecentlyUsed, UpdatableObject,
};
use crate::fail_stop::FailStopCell;
use crate::io::BatchKVStore;
use crate::logger::{log_error, LdkLogger, Logger};
use crate::payment::store::StoredPaymentDetails;
use crate::payment::{PaymentDetails, PaymentKind, PaymentStatus, TransactionType};
use crate::types::{OnchainPaymentTracker, PaymentStore, TombstoneStore};
use crate::wallet::payment_tracker::TrackedOnchainPayment;
use crate::Error;

/// The wallet's payment store and payment tracker, with the lock serializing their writers.
///
/// The writers must observe the payment record and its tracker entry (candidate history
/// included) as one consistent unit: wallet sync's event arms and the funding-record writers each
/// hold the lock from payment-id resolution through their last write. Without the lock, a
/// confirmation landing between a writer's two store writes sees the record but not the candidate
/// history — resolving the wrong payment id or stamping the confirmed candidate with another
/// candidate's figures — and a funding-record write landing inside an arm's decision sequence gets
/// overwritten by the arm's stale generic fallback.
///
/// The writes are methods of [`PaymentStoresGuard`], which only [`Self::lock`] hands out, so a
/// write compiles only for a holder of the lock. The reads are methods of this type and take no
/// lock; a caller whose write depends on what it read takes the lock first and reads through the
/// guard.
pub(super) struct PaymentStores {
    payment_store: Arc<PaymentStore>,
    payment_tracker: Arc<OnchainPaymentTracker>,
    update_lock: tokio::sync::Mutex<()>,
}

/// Exclusive access to the writers of a [`PaymentStores`], held by the holder of its lock and by
/// no one else. It dereferences to the stores, so their reads are available under the lock too.
#[must_use = "dropping the guard releases the lock at once"]
pub(super) struct PaymentStoresGuard<'a> {
    stores: &'a PaymentStores,
    _guard: tokio::sync::MutexGuard<'a, ()>,
}

impl PaymentStores {
    pub(super) fn new(
        payment_store: Arc<PaymentStore>,
        payment_tracker: Arc<OnchainPaymentTracker>,
    ) -> Self {
        Self {
            payment_store,
            payment_tracker,
            update_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// Takes the lock for as long as the returned guard lives.
    pub(super) async fn lock(&self) -> PaymentStoresGuard<'_> {
        PaymentStoresGuard {
            stores: self,
            _guard: self.update_lock.lock().await,
        }
    }

    /// The payment record stored under `id`, if any.
    pub(super) async fn payment(&self, id: &PaymentId) -> Result<Option<PaymentDetails>, Error> {
        self.payment_store.get(id).await
    }

    /// Like [`Self::payment`], telling a corrupt record apart from a failed read.
    pub(super) async fn payment_classified(
        &self,
        id: &PaymentId,
    ) -> Result<Option<PaymentDetails>, DataStoreReadError> {
        self.payment_store.get_classified(id).await
    }

    /// The tracker entry stored under `id`, if any.
    pub(super) async fn tracked_payment(
        &self,
        id: &PaymentId,
    ) -> Result<Option<TrackedOnchainPayment>, Error> {
        self.payment_tracker.get(id).await
    }

    /// The tracker entries matching `f`.
    pub(super) async fn tracked_payments<F: FnMut(&&TrackedOnchainPayment) -> bool>(
        &self,
        f: F,
    ) -> Vec<TrackedOnchainPayment> {
        self.payment_tracker.list_filter(f).await
    }
}

#[cfg(test)]
impl PaymentStores {
    /// The payment store itself, for tests to set up and inspect records around the wallet's API.
    pub(super) fn payment_store(&self) -> &PaymentStore {
        &self.payment_store
    }

    /// The payment tracker itself, for tests to set up and inspect entries around the
    /// wallet's API.
    pub(super) fn payment_tracker(&self) -> &OnchainPaymentTracker {
        &self.payment_tracker
    }
}

impl Deref for PaymentStoresGuard<'_> {
    type Target = PaymentStores;

    fn deref(&self) -> &Self::Target {
        self.stores
    }
}

impl PaymentStoresGuard<'_> {
    /// Stores `details`, merging its update into the record already stored under its id, if any.
    /// Returns whether anything was written.
    pub(super) async fn insert_or_update_payment(
        &self,
        details: PaymentDetails,
    ) -> Result<bool, Error> {
        self.stores.payment_store.insert_or_update(details).await
    }

    /// Removes the payment record stored under `id`, if any.
    pub(super) async fn remove_payment(&self, id: &PaymentId) -> Result<(), Error> {
        self.stores.payment_store.remove(id).await
    }

    /// Removes the payment record stored under `id`, if any, as
    /// [`PaymentStore::remove_leaving_tombstone`] does.
    pub(super) async fn remove_payment_leaving_tombstone(
        &self,
        id: &PaymentId,
        tombstones: &TombstoneStore,
        fail_stop: &FailStopCell,
    ) -> Result<(), Error> {
        self.stores
            .payment_store
            .remove_leaving_tombstone(id, tombstones, fail_stop)
            .await
    }

    /// Transforms the payment record stored under `id` through `f` and persists the result, all
    /// in one critical section of the store; see
    /// [`DataStore::mutate`](crate::data_store::DataStore::mutate).
    pub(super) async fn mutate_payment<F>(
        &self,
        id: &PaymentId,
        f: F,
    ) -> Result<Option<PaymentDetails>, Error>
    where
        F: FnOnce(Option<&PaymentDetails>) -> Option<PaymentDetails>,
    {
        self.stores.payment_store.mutate(id, f).await
    }

    /// Removes the tracker entry stored under `id`, if any.
    pub(super) async fn remove_tracked_payment(&self, id: &PaymentId) -> Result<(), Error> {
        self.stores.payment_tracker.remove(id).await
    }

    /// Transforms the tracker entry stored under `id` through `f` and persists the result,
    /// all in one critical section of the store; see
    /// [`DataStore::mutate`](crate::data_store::DataStore::mutate).
    pub(super) async fn mutate_tracked_payment<F>(
        &self,
        id: &PaymentId,
        f: F,
    ) -> Result<Option<TrackedOnchainPayment>, Error>
    where
        F: FnOnce(Option<&TrackedOnchainPayment>) -> Option<TrackedOnchainPayment>,
    {
        self.stores.payment_tracker.mutate(id, f).await
    }

    /// Atomically persists an on-chain payment update, its pending tracker entry (when
    /// `track_pending` is set and the resulting payment is `Pending`), and optional removal of a
    /// `stray_id` in one batch. Updates both caches only on commit; invalidates/re-syncs affected
    /// cache entries on ambiguous failure or cancellation.
    pub(super) async fn upsert_onchain_payment_and_tracker(
        &self,
        payment: PaymentDetails,
        track_pending: bool,
        conflicting_txids: Vec<Txid>,
        remove_stray: Option<PaymentId>,
    ) -> Result<(), Error> {
        // Lock order: `PaymentStores.update_lock` (held by caller) -> `payment_store` -> `payment_tracker`.
        let payment_guard = self.stores.payment_store.write_lock().await;
        let tracker_guard = self.stores.payment_tracker.write_lock().await;

        let id = payment.id;
        let incoming = StoredPaymentDetails::new_unemitted(payment);
        let existing_payment = payment_guard
            .lookup(&id)
            .await
            .map_err(DataStoreReadError::into_persistence_error)?;
        let (payment_to_write, effective_payment) = match existing_payment {
            Some(existing) => {
                let mut updated = existing.clone();
                if updated.update(incoming.to_update()) {
                    (Some(updated.clone()), updated)
                } else {
                    (None, existing)
                }
            }
            None => (Some(incoming.clone()), incoming),
        };

        let tracked_to_write =
            if track_pending && effective_payment.details.status == PaymentStatus::Pending {
                match &effective_payment.details.kind {
                    PaymentKind::Onchain { txid, tx_type, .. } => {
                        let channels = match tx_type {
                            Some(TransactionType::InteractiveFunding { channels }) => &channels[..],
                            _ => &[][..],
                        };
                        let existing_tracked = tracker_guard
                            .lookup(&id)
                            .await
                            .map_err(DataStoreReadError::into_persistence_error)?;
                        let mut changed = existing_tracked.is_none();
                        let mut entry = existing_tracked
                            .unwrap_or_else(|| TrackedOnchainPayment::new(id, *txid, Vec::new()));
                        changed |= entry.merge_observed(*txid, conflicting_txids);
                        changed |= entry.track_funding_channels(channels);
                        changed.then_some(entry)
                    }
                    _ => None,
                }
            } else {
                None
            };

        let remove_stray = remove_stray.filter(|stray_id| *stray_id != id);
        let remove_stray_tracker =
            remove_stray.filter(|stray_id| !tracker_guard.is_known_absent(stray_id));

        let mut ops = Vec::new();
        if let Some(ref record) = payment_to_write {
            ops.push(payment_guard.put_op(record));
        }
        if let Some(ref entry) = tracked_to_write {
            ops.push(tracker_guard.put_op(entry));
        }
        if let Some(stray_id) = remove_stray_tracker {
            ops.push(tracker_guard.remove_op(&stray_id));
        }
        if let Some(stray_id) = remove_stray {
            ops.push(payment_guard.remove_op(&stray_id));
        }

        if ops.is_empty() {
            return Ok(());
        }

        struct InvalidateOnDrop<'a> {
            payment_guard: &'a DataStoreWriteGuard<
                'a,
                StoredPaymentDetails,
                Arc<Logger>,
                KeepLeastRecentlyUsed,
            >,
            tracker_guard:
                &'a DataStoreWriteGuard<'a, TrackedOnchainPayment, Arc<Logger>, KeepAllEntries>,
            payment_ids: Vec<PaymentId>,
            tracker_ids: Vec<PaymentId>,
            armed: bool,
        }

        impl Drop for InvalidateOnDrop<'_> {
            fn drop(&mut self) {
                if self.armed {
                    for id in &self.payment_ids {
                        self.payment_guard.invalidate(id);
                    }
                    for id in &self.tracker_ids {
                        self.tracker_guard.invalidate(id);
                    }
                }
            }
        }

        let mut payment_ids = Vec::new();
        if payment_to_write.is_some() {
            payment_ids.push(id);
        }
        if let Some(stray_id) = remove_stray {
            payment_ids.push(stray_id);
        }
        let mut tracker_ids = Vec::new();
        if tracked_to_write.is_some() {
            tracker_ids.push(id);
        }
        if let Some(stray_id) = remove_stray_tracker {
            tracker_ids.push(stray_id);
        }

        let mut guard = InvalidateOnDrop {
            payment_guard: &payment_guard,
            tracker_guard: &tracker_guard,
            payment_ids,
            tracker_ids,
            armed: true,
        };

        let result = BatchKVStore::write_batch(payment_guard.kv_store(), ops).await;
        if let Err(e) = result {
            log_error!(
                payment_guard.logger(),
                "Batch write for on-chain payment {} failed due to: {}",
                id,
                e
            );
            // Leave `guard` armed so dropping it marks every touched id stale with no `.await`.
            return Err(Error::PersistenceFailed);
        }
        guard.armed = false;
        drop(guard);

        if let Some(record) = payment_to_write {
            payment_guard.commit_insert(record);
        }
        if let Some(entry) = tracked_to_write {
            tracker_guard.commit_insert(entry);
        }
        if let Some(stray_id) = remove_stray {
            tracker_guard.commit_remove(&stray_id);
            payment_guard.commit_remove(&stray_id);
        }

        Ok(())
    }
}
