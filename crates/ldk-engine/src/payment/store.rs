// This file is Copyright its original authors, visible in version control history.
//
// This file is licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. You may not use this file except in
// accordance with one or both of these licenses.

use std::collections::HashMap;
use std::ops::Deref;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bitcoin::secp256k1::PublicKey;
use bitcoin::{BlockHash, Txid};
use lightning::events::PaymentFailureReason;
use lightning::ln::channelmanager::{PaymentId, RecentPaymentDetails};
use lightning::ln::msgs::DecodeError;
use lightning::ln::types::ChannelId;
use lightning::offers::offer::OfferId;
use lightning::util::ser::{Readable, Writeable};
use lightning::{
    _init_and_read_len_prefixed_tlv_fields, impl_writeable_tlv_based,
    impl_writeable_tlv_based_enum, write_tlv_fields,
};
use lightning_types::payment::{PaymentHash, PaymentPreimage, PaymentSecret};
use lightning_types::string::UntrustedString;

use crate::data_store::{
    DataStore, DataStorePage, DataStoreReadError, DataStoreUpdateResult, DataStoreWriteGuard,
    KeepLeastRecentlyUsed, PeekRead, StorableObject, StorableObjectId, StorableObjectUpdate,
    UpdatableObject,
};
use crate::fail_stop::{FailStopCell, FailStopOperation};
use crate::io::BatchKVStore;
use crate::logger::{log_error, LdkLogger, Logger};
use crate::payment::attempt::{plan_removal, RemovalPlan};
use crate::payment::hash_index::{PaymentHashEntry, PaymentHashIndex};
use crate::payment::reservation::{
    decide_reserve, listed_for, may_end, reconcile, refuse_existing, Ended, Reconcile,
    RepairTemplate, ReservationEntry, ReservationIndex, ReserveDecision, ReserveOutcome,
    ReserveRefusal,
};
use crate::payment::tombstone::{OutboundTombstone, TombstoneStore};
use crate::types::DynStore;
use crate::{hex_utils, Error};

/// An opaque token used to continue a paginated listing.
///
/// See [`Node::list_payments`] for how to use it.
///
/// [`Node::list_payments`]: crate::Node::list_payments
pub type PageToken = lightning::util::persist::PageToken;

/// A page of payments, as returned by [`Node::list_payments`].
///
/// [`Node::list_payments`]: crate::Node::list_payments
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaymentDetailsPage {
    /// The payments in this page, ordered from most recently created to least recently created.
    ///
    /// Note this may hold fewer payments than the storage backend's page size even when further
    /// pages remain, so iterate until `next_page_token` is `None` rather than until a short page.
    pub payments: Vec<PaymentDetails>,
    /// The token to pass to the next [`Node::list_payments`] call, or `None` if this was the last
    /// page.
    ///
    /// [`Node::list_payments`]: crate::Node::list_payments
    pub next_page_token: Option<PageToken>,
}

/// Represents a payment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaymentDetails {
    /// The identifier of this payment.
    pub id: PaymentId,
    /// The kind of the payment.
    pub kind: PaymentKind,
    /// The amount transferred.
    ///
    /// For inbound Lightning payments, this excludes any fee withheld by our channel
    /// counterparty once the payment is observed.
    ///
    /// Pending invoices created with v0.7 or earlier can retain the requested amount, minus
    /// any recorded counterparty fee, until another payment event updates them.
    ///
    /// Will be `None` for variable-amount payments until we receive them.
    pub amount_msat: Option<u64>,
    /// The fees that were paid for this payment.
    ///
    /// For Lightning payments, this will only be updated for outbound payments once they
    /// succeeded.
    ///
    /// Will be `None` for Lightning payments made with LDK Node v0.4.x and earlier.
    pub fee_paid_msat: Option<u64>,
    /// The direction of the payment.
    pub direction: PaymentDirection,
    /// The status of the payment.
    pub status: PaymentStatus,
    /// The timestamp, in seconds since start of the UNIX epoch, when this entry was last updated.
    pub latest_update_timestamp: u64,
}

impl PaymentDetails {
    pub(crate) fn new(
        id: PaymentId,
        kind: PaymentKind,
        amount_msat: Option<u64>,
        fee_paid_msat: Option<u64>,
        direction: PaymentDirection,
        status: PaymentStatus,
    ) -> Self {
        let latest_update_timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::from_secs(0))
            .as_secs();
        Self {
            id,
            kind,
            amount_msat,
            fee_paid_msat,
            direction,
            status,
            latest_update_timestamp,
        }
    }

    /// Sets [`Self::latest_update_timestamp`] to now, for a write that changes the record without
    /// [`UpdatableObject::update`].
    pub(crate) fn stamp(&mut self) {
        self.latest_update_timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::from_secs(0))
            .as_secs();
    }
}

// Fork-private odd TLVs so an upstream field taking 11 or 13 cannot be misread on rebase.
const EMITTED_CLAIM_IDS_TLV_TYPE: u64 = 1_000_001;
const ATTEMPT_TLV_TYPE: u64 = 1_000_003;
const FAILURE_REASON_TLV_TYPE: u64 = 1_000_005;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StoredPaymentDetails {
    pub(crate) details: PaymentDetails,
    pub(crate) emitted_claim_ids: Vec<PaymentId>,
    /// The outbound Lightning attempt this record holds; see [`crate::payment::attempt`].
    /// `None` on a record written before attempts were numbered, which counts as attempt 0.
    pub(crate) attempt: Option<u32>,
    /// Why the attempt failed, written with the Failed transition and cleared by a new attempt.
    pub(crate) failure_reason: Option<PaymentFailureReason>,
}

impl StoredPaymentDetails {
    pub(crate) fn new_unemitted(details: PaymentDetails) -> Self {
        Self {
            details,
            emitted_claim_ids: Vec::new(),
            attempt: None,
            failure_reason: None,
        }
    }

    pub(crate) fn new_with_emitted_claim(details: PaymentDetails, claim_id: PaymentId) -> Self {
        Self {
            details,
            emitted_claim_ids: vec![claim_id],
            attempt: None,
            failure_reason: None,
        }
    }

    pub(crate) fn new_attempt(details: PaymentDetails, attempt: u32) -> Self {
        Self {
            details,
            emitted_claim_ids: Vec::new(),
            attempt: Some(attempt),
            failure_reason: None,
        }
    }
}

fn write_payment_details_tlv<W: lightning::util::ser::Writer>(
    details: &PaymentDetails,
    emitted_claim_ids: &[PaymentId],
    attempt: Option<u32>,
    failure_reason: Option<PaymentFailureReason>,
    writer: &mut W,
) -> Result<(), lightning::io::Error> {
    // Pending BOLT11 amounts have historically been gross on disk. Keep that encoding
    // so reads can always subtract the fee exactly once, including after a restart.
    let mut amount_msat = details.amount_msat;
    if details.direction == PaymentDirection::Inbound && details.status == PaymentStatus::Pending {
        if let (
            Some(amount),
            PaymentKind::Bolt11 {
                counterparty_skimmed_fee_msat: Some(fee),
                ..
            },
        ) = (amount_msat, &details.kind)
        {
            amount_msat = Some(amount.saturating_add(*fee));
        }
    }
    write_tlv_fields!(writer, {
        (0, details.id, required), // Used to be `hash` for v0.2.1 and prior
        // 2 used to be `preimage` before it was moved to `kind` in v0.3.0
        (2, None::<Option<PaymentPreimage>>, required),
        (3, details.kind, required),
        // 4 used to be `secret` before it was moved to `kind` in v0.3.0
        (4, None::<Option<PaymentSecret>>, required),
        (5, details.latest_update_timestamp, required),
        (6, amount_msat, required),
        (7, details.fee_paid_msat, option),
        (8, details.direction, required),
        (10, details.status, required),
        (EMITTED_CLAIM_IDS_TLV_TYPE, *emitted_claim_ids, optional_vec),
        (ATTEMPT_TLV_TYPE, attempt, option),
        (FAILURE_REASON_TLV_TYPE, failure_reason, upgradable_option)
    });
    Ok(())
}

fn read_payment_details_tlv<R: lightning::io::Read>(
    reader: &mut R,
) -> Result<StoredPaymentDetails, DecodeError> {
    _init_and_read_len_prefixed_tlv_fields!(reader, {
        (0, id, required), // Used to be `hash`
        (2, preimage, required),
        (3, kind_opt, option),
        (4, secret, required),
        // Not the clock: a resumed migration must encode the same bytes again.
        (5, latest_update_timestamp, (default_value, 0u64)),
        (6, amount_msat, required),
        (7, fee_paid_msat, option),
        (8, direction, required),
        (10, status, required),
        (EMITTED_CLAIM_IDS_TLV_TYPE, emitted_claim_ids, optional_vec),
        (ATTEMPT_TLV_TYPE, attempt, option),
        (FAILURE_REASON_TLV_TYPE, failure_reason, upgradable_option)
    });

    let id: PaymentId = id.0.ok_or(DecodeError::InvalidValue)?;
    let preimage: Option<PaymentPreimage> = preimage.0.ok_or(DecodeError::InvalidValue)?;
    let secret: Option<PaymentSecret> = secret.0.ok_or(DecodeError::InvalidValue)?;
    let latest_update_timestamp: u64 =
        latest_update_timestamp.0.ok_or(DecodeError::InvalidValue)?;
    let mut amount_msat: Option<u64> = amount_msat.0.ok_or(DecodeError::InvalidValue)?;
    let direction: PaymentDirection = direction.0.ok_or(DecodeError::InvalidValue)?;
    let status: PaymentStatus = status.0.ok_or(DecodeError::InvalidValue)?;

    let kind = if let Some(kind) = kind_opt {
        // If we serialized the payment kind, use it.
        // This will always be the case for any version after v0.2.1.
        kind
    } else {
        // Otherwise we persisted with v0.2.1 or before, and puzzle together the kind from the
        // provided fields.

        // We used to track everything by hash, but switched to track everything by id
        // post-v0.2.1. As both are serialized identically, we just switched the `0`-type field above
        // from `PaymentHash` to `PaymentId` and serialize a separate `PaymentHash` in
        // `PaymentKind` when needed. Here, for backwards compat, we can just re-create the
        // `PaymentHash` from the id, as 'back then' `payment_hash == payment_id` was always
        // true.
        let hash = PaymentHash(id.0);

        if secret.is_some() {
            PaymentKind::Bolt11 {
                hash,
                preimage,
                secret,
                counterparty_skimmed_fee_msat: None,
            }
        } else {
            PaymentKind::Spontaneous { hash, preimage }
        }
    };

    // Only pending inbound BOLT11 records use the historical gross encoding.
    // Completed amounts already exclude the fee and must not be adjusted again.
    if direction == PaymentDirection::Inbound && status == PaymentStatus::Pending {
        if let (
            Some(amount),
            PaymentKind::Bolt11 {
                counterparty_skimmed_fee_msat: Some(fee),
                ..
            },
        ) = (amount_msat, &kind)
        {
            amount_msat = Some(amount.saturating_sub(*fee));
        }
    }

    let details = PaymentDetails {
        id,
        kind,
        amount_msat,
        fee_paid_msat,
        direction,
        status,
        latest_update_timestamp,
    };
    Ok(StoredPaymentDetails {
        details,
        emitted_claim_ids: emitted_claim_ids.unwrap_or_default(),
        attempt,
        failure_reason,
    })
}

impl Writeable for PaymentDetails {
    fn write<W: lightning::util::ser::Writer>(
        &self,
        writer: &mut W,
    ) -> Result<(), lightning::io::Error> {
        write_payment_details_tlv(self, &[], None, None, writer)
    }
}

impl Readable for PaymentDetails {
    fn read<R: lightning::io::Read>(reader: &mut R) -> Result<PaymentDetails, DecodeError> {
        read_payment_details_tlv(reader).map(|stored| stored.details)
    }
}

impl Writeable for StoredPaymentDetails {
    fn write<W: lightning::util::ser::Writer>(
        &self,
        writer: &mut W,
    ) -> Result<(), lightning::io::Error> {
        write_payment_details_tlv(
            &self.details,
            &self.emitted_claim_ids,
            self.attempt,
            self.failure_reason,
            writer,
        )
    }
}

impl Readable for StoredPaymentDetails {
    fn read<R: lightning::io::Read>(reader: &mut R) -> Result<StoredPaymentDetails, DecodeError> {
        read_payment_details_tlv(reader)
    }
}

impl StorableObject for StoredPaymentDetails {
    type Id = PaymentId;

    fn id(&self) -> Self::Id {
        self.details.id
    }
}

impl UpdatableObject for StoredPaymentDetails {
    type Update = PaymentDetailsUpdate;

    fn update(&mut self, update: Self::Update) -> bool {
        let emitted_claim_id = update.emitted_claim_id;
        let mut updated = self.details.update(update);
        if let Some(claim_id) = emitted_claim_id {
            if !self.emitted_claim_ids.contains(&claim_id) {
                self.emitted_claim_ids.push(claim_id);
                updated = true;
            }
        }
        updated
    }

    fn to_update(&self) -> Self::Update {
        self.details.to_update()
    }
}

/// Why a failed outbound Lightning payment failed, as far as the node recorded it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureProvenance {
    /// The payment failed before this node recorded reasons, so it has none.
    Legacy,
    /// The reason the node recorded with the failure: LDK's, or `None` where LDK gave none,
    /// such as for an attempt LDK never received.
    Recorded(Option<PaymentFailureReason>),
}

/// A payment's details, and why it failed, from one read of its record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaymentRecord {
    /// The payment's details, as [`Node::payment`] returns them.
    ///
    /// [`Node::payment`]: crate::Node::payment
    pub details: PaymentDetails,
    /// `Some` exactly when the payment is a failed outbound Lightning payment.
    pub failure: Option<FailureProvenance>,
}

impl From<StoredPaymentDetails> for PaymentRecord {
    fn from(stored: StoredPaymentDetails) -> Self {
        let failed = stored.details.direction == PaymentDirection::Outbound
            && stored.details.kind.is_lightning_payment()
            && stored.details.status == PaymentStatus::Failed;
        let failure = failed.then(|| match stored.attempt {
            None => FailureProvenance::Legacy,
            Some(_) => FailureProvenance::Recorded(stored.failure_reason),
        });
        Self {
            details: stored.details,
            failure,
        }
    }
}

pub(crate) struct PaymentStore<L: Deref = Arc<Logger>>(
    DataStore<StoredPaymentDetails, L, KeepLeastRecentlyUsed>,
)
where
    L::Target: LdkLogger;

impl<L: Deref> PaymentStore<L>
where
    L::Target: LdkLogger,
{
    pub(crate) fn new(
        objects: Vec<StoredPaymentDetails>,
        cache_policy: KeepLeastRecentlyUsed,
        primary_namespace: String,
        secondary_namespace: String,
        kv_store: Arc<DynStore>,
        logger: L,
    ) -> Self {
        Self(DataStore::new(
            objects,
            cache_policy,
            primary_namespace,
            secondary_namespace,
            kv_store,
            logger,
        ))
    }

    pub(crate) async fn get(&self, id: &PaymentId) -> Result<Option<PaymentDetails>, Error> {
        self.0
            .get(id)
            .await
            .map(|opt| opt.map(|stored| stored.details))
    }

    pub(crate) async fn get_classified(
        &self,
        id: &PaymentId,
    ) -> Result<Option<PaymentDetails>, DataStoreReadError> {
        self.0
            .get_classified(id)
            .await
            .map(|opt| opt.map(|stored| stored.details))
    }

    /// See [`DataStore::peek_many_classified`].
    pub(crate) async fn peek_many_classified(
        &self,
        ids: &[PaymentId],
    ) -> Result<HashMap<PaymentId, PeekRead<PaymentDetails>>, Error> {
        let reads = self.0.peek_many_classified(ids).await?;
        Ok(reads
            .into_iter()
            .map(|(id, read)| {
                let read = match read {
                    PeekRead::Absent => PeekRead::Absent,
                    PeekRead::Corrupt => PeekRead::Corrupt,
                    PeekRead::Found(stored) => PeekRead::Found(stored.details),
                };
                (id, read)
            })
            .collect())
    }

    pub(crate) async fn get_stored(
        &self,
        id: &PaymentId,
    ) -> Result<Option<StoredPaymentDetails>, Error> {
        self.0.get(id).await
    }

    pub(crate) async fn get_stored_classified(
        &self,
        id: &PaymentId,
    ) -> Result<Option<StoredPaymentDetails>, DataStoreReadError> {
        self.0.get_classified(id).await
    }

    /// Like [`Self::get_stored`], refused with [`Error::FailStopped`] once `fail_stop` is set.
    pub(crate) async fn get_stored_admitted(
        &self,
        id: &PaymentId,
        fail_stop: &FailStopCell,
    ) -> Result<Option<StoredPaymentDetails>, Error> {
        self.0.get_admitted(id, fail_stop).await
    }

    pub(crate) async fn list_page(
        &self,
        page_token: Option<lightning::util::persist::PageToken>,
    ) -> Result<DataStorePage<PaymentDetails>, Error> {
        let page = self.0.list_page(page_token).await?;
        Ok(DataStorePage {
            objects: page
                .objects
                .into_iter()
                .map(|stored| stored.details)
                .collect(),
            next_page_token: page.next_page_token,
        })
    }

    pub(crate) async fn insert(&self, details: PaymentDetails) -> Result<(), Error> {
        debug_assert!(details.kind.is_lightning_payment());
        // Outbound records never carry `emitted_claim_ids`, so skip the lookup round trip.
        if details.direction == PaymentDirection::Outbound {
            return self
                .0
                .insert(StoredPaymentDetails::new_unemitted(details))
                .await;
        }
        let id = details.id;
        self.0
            .mutate(&id, |existing| {
                Some(StoredPaymentDetails {
                    details,
                    emitted_claim_ids: existing
                        .map(|stored| stored.emitted_claim_ids.clone())
                        .unwrap_or_default(),
                    attempt: existing.and_then(|stored| stored.attempt),
                    failure_reason: existing.and_then(|stored| stored.failure_reason),
                })
            })
            .await?;
        Ok(())
    }

    pub(crate) async fn insert_stored(&self, stored: StoredPaymentDetails) -> Result<(), Error> {
        debug_assert!(stored.details.kind.is_lightning_payment());
        self.0.insert(stored).await
    }

    pub(crate) async fn update(
        &self,
        update: PaymentDetailsUpdate,
    ) -> Result<DataStoreUpdateResult, Error> {
        self.0.update(update).await
    }

    pub(crate) async fn mutate<F>(
        &self,
        id: &PaymentId,
        f: F,
    ) -> Result<Option<PaymentDetails>, Error>
    where
        F: FnOnce(Option<&PaymentDetails>) -> Option<PaymentDetails>,
    {
        self.0
            .mutate(id, |existing| {
                let preserved = existing
                    .map(|stored| stored.emitted_claim_ids.clone())
                    .unwrap_or_default();
                let attempt = existing.and_then(|stored| stored.attempt);
                let failure_reason = existing.and_then(|stored| stored.failure_reason);
                f(existing.map(|stored| &stored.details)).map(|details| {
                    debug_assert!(details.kind.is_lightning_payment());
                    StoredPaymentDetails {
                        details,
                        emitted_claim_ids: preserved,
                        attempt,
                        failure_reason,
                    }
                })
            })
            .await
            .map(|opt| opt.map(|stored| stored.details))
    }

    /// Mutates an outbound Lightning payment record and atomically updates `tender / payment_hashes`
    /// when `payment_hash` is known and not yet indexed for `id`, guarded by `fail_stop` (J11).
    pub(crate) async fn mutate_outbound_with_hash_index_guarded<F>(
        &self,
        id: &PaymentId,
        payment_hash: Option<PaymentHash>,
        hash_index: &PaymentHashIndex,
        fail_stop: &FailStopCell,
        operation: FailStopOperation,
        f: F,
    ) -> Result<Option<StoredPaymentDetails>, Error>
    where
        F: FnOnce(Option<&StoredPaymentDetails>) -> Option<StoredPaymentDetails>,
    {
        // Lock order: `claim_lock` -> `lightning_store.mutation_lock`.
        let claim_guard = match payment_hash {
            Some(_) => Some(hash_index.lock_claim().await),
            None => None,
        };
        let payment_guard = self.0.write_lock().await;
        fail_stop.admit()?;
        let current = payment_guard
            .lookup(id)
            .await
            .map_err(DataStoreReadError::into_persistence_error)?;
        let Some(updated) = f(current.as_ref()) else {
            return Ok(None);
        };
        debug_assert!(updated.details.kind.is_lightning_payment());
        debug_assert_eq!(updated.details.id, *id);

        let hash_update = match (payment_hash, claim_guard.as_ref()) {
            (Some(hash), Some(guard)) => hash_index
                .plan_outbound_update_with_guard(
                    guard,
                    &payment_guard,
                    &hash,
                    *id,
                    updated.details.status,
                )
                .await?
                .map(|entry| (hash, entry)),
            _ => None,
        };

        // Before the write, so an ambiguous or cancelled one leaves no stale record to read.
        payment_guard.invalidate(id);
        let mut ops = Vec::with_capacity(1 + usize::from(hash_update.is_some()));
        ops.push(payment_guard.put_op(&updated));
        if let Some((hash, ref entry)) = hash_update {
            hash_index.pre_evict(&hash);
            ops.push(PaymentHashIndex::entry_op(&hash, Some(entry)));
        }

        // Armed after lock guards so cancellation records fail-stop before releasing locks.
        let armed = fail_stop.arm(operation, *id);
        let written = BatchKVStore::write_batch(payment_guard.kv_store(), ops).await;
        armed.observe(written).map_err(|e| {
            log_error!(
                payment_guard.logger(),
                "Outbound payment batch write for {} failed due to: {}",
                id,
                e
            );
            if let Some((hash, _)) = hash_update {
                hash_index.pre_evict(&hash);
            }
            Error::PersistenceFailed
        })?;
        payment_guard.commit_insert(updated.clone());
        if let Some((hash, entry)) = hash_update {
            hash_index.commit_entry(hash, Some(entry));
        }
        Ok(Some(updated))
    }

    pub(crate) async fn write_lock(
        &self,
    ) -> DataStoreWriteGuard<'_, StoredPaymentDetails, L, KeepLeastRecentlyUsed> {
        self.0.write_lock().await
    }

    /// Reserves the template record's key for a new attempt, deciding under the mutation lock (J2)
    /// and committing the index entry, Pending record, and payment-hash index atomically (J1).
    /// `recent` is LDK's `list_recent_payments`, read under the lock for J9 when `hash` is given.
    pub(crate) async fn reserve<R: FnOnce() -> Vec<RecentPaymentDetails>>(
        &self,
        template: &RepairTemplate,
        hash: Option<PaymentHash>,
        hash_index: &PaymentHashIndex,
        tombstones: &TombstoneStore<L>,
        index: &ReservationIndex<L>,
        fail_stop: &FailStopCell,
        recent: R,
    ) -> Result<ReserveOutcome, Error> {
        debug_assert!(template.record.kind.is_lightning_payment());
        let id = template.record.id;
        // Lock order: `claim_lock` -> `lightning_store` -> `tombstones` -> `reservation_index`.
        let claim_guard = match hash {
            Some(_) => Some(hash_index.lock_claim().await),
            None => None,
        };
        let payment_guard = self.0.write_lock().await;
        fail_stop.admit()?;
        let current = payment_guard
            .lookup(&id)
            .await
            .map_err(DataStoreReadError::into_persistence_error)?;
        if let Some(refusal) = refuse_existing(current.as_ref()) {
            return Ok(ReserveOutcome::Refused(refusal));
        }
        let existing_hash_entry = match (hash, claim_guard.as_ref()) {
            (Some(h), Some(guard)) => hash_index
                .get_locked(guard, &h)
                .await
                .map_err(DataStoreReadError::into_persistence_error)?,
            _ => None,
        };
        if let Some(in_id) = existing_hash_entry.and_then(|entry| entry.inbound) {
            if let Some(in_rec) = payment_guard
                .lookup(&in_id)
                .await
                .map_err(DataStoreReadError::into_persistence_error)?
            {
                if in_rec.details.direction == PaymentDirection::Inbound {
                    return Ok(ReserveOutcome::Refused(ReserveRefusal::OtherPayment {
                        direction: PaymentDirection::Inbound,
                    }));
                }
            }
        }
        let indexed_send = existing_hash_entry
            .and_then(|entry| entry.outbound)
            .filter(|out_id| *out_id != id);
        if let (Some(h), Some(out_id)) = (hash, indexed_send) {
            if let Some(out_rec) = payment_guard
                .lookup(&out_id)
                .await
                .map_err(DataStoreReadError::into_persistence_error)?
            {
                if hash_index.names_send(&h, &out_rec.details)?
                    && out_rec.details.status != PaymentStatus::Failed
                {
                    return Ok(ReserveOutcome::Refused(ReserveRefusal::SentUnderOtherId {
                        payment_id: out_id,
                        status: out_rec.details.status,
                    }));
                }
            }
        }
        let removed = tombstones.get(&id).await?;
        let listed = hash
            .map(|hash| listed_for(&recent(), &hash))
            .unwrap_or_default();
        let decision = decide_reserve(
            current.as_ref(),
            removed.as_ref(),
            &listed,
            hash.as_ref(),
            template,
        );
        let hash_update = hash.and_then(|h| {
            let existing = existing_hash_entry.unwrap_or_default();
            (existing.outbound != Some(id)).then_some((
                h,
                PaymentHashEntry {
                    inbound: existing.inbound,
                    outbound: Some(id),
                },
            ))
        });
        match decision {
            ReserveDecision::Refuse(refusal) => Ok(ReserveOutcome::Refused(refusal)),
            ReserveDecision::Repair { mut record } => {
                debug_assert!(record.details.kind.is_lightning_payment());
                record.details.stamp();
                let attempt = record.attempt.unwrap_or(0);
                payment_guard.invalidate(&id);
                let mut ops = Vec::with_capacity(1 + usize::from(hash_update.is_some()));
                ops.push(payment_guard.put_op(&record));
                if let Some((h, ref entry)) = hash_update {
                    hash_index.pre_evict(&h);
                    ops.push(PaymentHashIndex::entry_op(&h, Some(entry)));
                }
                // Armed after `payment_guard`, so it drops first and sets fail-stop before unlock.
                let armed = fail_stop.arm(FailStopOperation::RepairWrite, id);
                let written = BatchKVStore::write_batch(payment_guard.kv_store(), ops).await;
                armed.observe(written).map_err(|e| {
                    log_error!(
                        payment_guard.logger(),
                        "Repair batch write for payment {} failed due to: {}",
                        id,
                        e
                    );
                    payment_guard.invalidate(&id);
                    if let Some((h, _)) = hash_update {
                        hash_index.pre_evict(&h);
                    }
                    Error::PersistenceFailed
                })?;
                payment_guard.commit_insert(record);
                if let Some((h, entry)) = hash_update {
                    hash_index.commit_entry(h, Some(entry));
                }
                Ok(ReserveOutcome::Repaired { attempt })
            }
            ReserveDecision::Reserve { attempt } => {
                // Lock order: `claim_lock` -> `payment_store.mutation_lock` -> `index.mutation_lock`.
                let index_guard = index.write_lock().await;
                fail_stop.admit()?;
                let entry = ReservationEntry { id, attempt };
                let record = StoredPaymentDetails::new_attempt(template.record.clone(), attempt);
                // Before the write, so an ambiguous or cancelled one leaves no stale entry to read.
                index_guard.invalidate(&id);
                payment_guard.invalidate(&id);
                let mut ops = Vec::with_capacity(2 + usize::from(hash_update.is_some()));
                ops.push(index_guard.put_op(&entry));
                ops.push(payment_guard.put_op(&record));
                if let Some((h, ref hash_entry)) = hash_update {
                    hash_index.pre_evict(&h);
                    ops.push(PaymentHashIndex::entry_op(&h, Some(hash_entry)));
                }
                // Armed after all lock guards, so it drops first on cancellation.
                let armed = fail_stop.arm(FailStopOperation::ReserveWrite, id);
                let written = BatchKVStore::write_batch(payment_guard.kv_store(), ops).await;
                armed.observe(written).map_err(|e| {
                    log_error!(
                        payment_guard.logger(),
                        "Reservation batch write for payment {} failed due to: {}",
                        id,
                        e
                    );
                    index_guard.invalidate(&id);
                    payment_guard.invalidate(&id);
                    if let Some((h, _)) = hash_update {
                        hash_index.pre_evict(&h);
                    }
                    Error::PersistenceFailed
                })?;
                index_guard.commit_insert(entry);
                payment_guard.commit_insert(record);
                if let Some((h, hash_entry)) = hash_update {
                    hash_index.commit_entry(h, Some(hash_entry));
                }
                Ok(ReserveOutcome::Reserved { attempt })
            }
        }
    }

    /// Writes Failed with `reason` over the record only while it is Pending at `attempt` (r1), and
    /// returns whether it did. A payment-path write (J11).
    pub(crate) async fn roll_back(
        &self,
        id: &PaymentId,
        attempt: u32,
        reason: Option<PaymentFailureReason>,
        fail_stop: &FailStopCell,
    ) -> Result<bool, Error> {
        let written = self
            .0
            .mutate_guarded(
                id,
                fail_stop,
                FailStopOperation::RollbackWrite,
                *id,
                |current| {
                    let current = current?;
                    let pending_at_attempt = current.details.status == PaymentStatus::Pending
                        && current.attempt == Some(attempt);
                    pending_at_attempt.then(|| {
                        let mut failed = current.clone();
                        failed.details.status = PaymentStatus::Failed;
                        failed.details.stamp();
                        failed.failure_reason = reason;
                        failed
                    })
                },
            )
            .await?;
        Ok(written.is_some())
    }

    /// Removes the index entry for `attempt` while the record under `id`, read under the mutation
    /// lock, is in the state `ended` names (J10). Writes nothing to the record, and returns
    /// whether it removed the entry.
    pub(crate) async fn end_reservation(
        &self,
        id: &PaymentId,
        attempt: u32,
        ended: Ended,
        index: &ReservationIndex<L>,
        fail_stop: &FailStopCell,
    ) -> Result<bool, Error> {
        let mut removed = false;
        let removed_ref = &mut removed;
        self.0
            .mutate_with_guarded(id, fail_stop, *id, |current| async move {
                if may_end(current.as_ref(), attempt, ended) {
                    *removed_ref = index.close(*id, attempt, fail_stop).await?;
                }
                Ok(None)
            })
            .await?;
        Ok(removed)
    }

    /// Settles `entry` at start (r3): drops a stale one, keeps one whose attempt LDK lists,
    /// finishes an already-failed entry whose delivery was interrupted, and otherwise writes
    /// Failed over its Pending record. Returns `Some((hash, reason))` when an event must be
    /// emitted, leaving the entry for the caller to end after publishing (J6).
    pub(crate) async fn reconcile_entry(
        &self,
        entry: &ReservationEntry,
        listed: &std::collections::HashSet<PaymentId>,
        index: &ReservationIndex<L>,
        fail_stop: &FailStopCell,
    ) -> Result<Option<(Option<PaymentHash>, Option<PaymentFailureReason>)>, Error> {
        let mut released = None;
        let released_ref = &mut released;
        self.0
            .mutate_with_guarded(&entry.id, fail_stop, entry.id, |current| async move {
                match reconcile(current.as_ref(), entry, listed) {
                    Reconcile::DropEntry => {
                        index.close(entry.id, entry.attempt, fail_stop).await?;
                        Ok(None)
                    }
                    Reconcile::FinishRelease { hash, reason } => {
                        *released_ref = Some((hash, reason));
                        Ok(None)
                    }
                    Reconcile::Keep => Ok(None),
                    Reconcile::Release { mut failed, hash } => {
                        failed.details.stamp();
                        *released_ref = Some((hash, None));
                        Ok(Some((failed, FailStopOperation::ReconcileWrite)))
                    }
                }
            })
            .await?;
        Ok(released)
    }

    /// Removes the record under `id` and atomically updates `tender / payment_hashes` (clearing
    /// only this payment's direction). A finished outbound Lightning send commits its tombstone
    /// and deletes the record atomically when the tombstone must advance (J8, J11); one still in
    /// flight is refused with [`Error::PaymentInFlight`].
    pub(crate) async fn remove_leaving_tombstone(
        &self,
        claim_guard: &tokio::sync::MutexGuard<'_, ()>,
        id: &PaymentId,
        hash_index: &PaymentHashIndex,
        tombstones: &TombstoneStore<L>,
        fail_stop: &FailStopCell,
    ) -> Result<(), Error> {
        let payment_guard = self.0.write_lock().await;
        fail_stop.admit()?;
        let Some(current) = payment_guard
            .lookup(id)
            .await
            .map_err(DataStoreReadError::into_persistence_error)?
        else {
            return Ok(());
        };
        let hash_update = match current.details.kind.payment_hash() {
            Some(hash) => hash_index
                .plan_partial_remove_locked(claim_guard, &hash, current.details.direction, *id)
                .await?
                .map(|next| (hash, next)),
            None => None,
        };
        match plan_removal(&current) {
            RemovalPlan::InFlight => Err(Error::PaymentInFlight),
            RemovalPlan::Plain => {
                // Pre-evict touched cache entries before executing the batch.
                payment_guard.invalidate(id);
                let mut ops = Vec::with_capacity(1 + usize::from(hash_update.is_some()));
                ops.push(payment_guard.remove_op(id));
                if let Some((hash, ref next)) = hash_update {
                    hash_index.pre_evict(&hash);
                    ops.push(PaymentHashIndex::entry_op(&hash, next.as_ref()));
                }
                BatchKVStore::write_batch(payment_guard.kv_store(), ops)
                    .await
                    .map_err(|e| {
                        log_error!(
                            payment_guard.logger(),
                            "Removing inbound payment {} failed due to: {}",
                            id,
                            e
                        );
                        payment_guard.invalidate(id);
                        if let Some((hash, _)) = hash_update {
                            hash_index.pre_evict(&hash);
                        }
                        Error::PersistenceFailed
                    })?;
                payment_guard.commit_remove(id);
                if let Some((hash, next)) = hash_update {
                    hash_index.commit_entry(hash, next);
                }
                Ok(())
            }
            RemovalPlan::Tombstone { attempt } => {
                // Lock order: `claim_lock` -> `payment_store.mutation_lock` -> `tombstones.mutation_lock`.
                let tombstone_guard = tombstones.write_lock().await;
                fail_stop.admit()?;
                let current_tombstone = tombstone_guard
                    .lookup(id)
                    .await
                    .map_err(DataStoreReadError::into_persistence_error)?;
                let updated_tombstone = match current_tombstone {
                    Some(existing) if existing.attempt >= attempt => None,
                    _ => Some(OutboundTombstone { id: *id, attempt }),
                };
                let mut ops = Vec::with_capacity(
                    1 + usize::from(updated_tombstone.is_some())
                        + usize::from(hash_update.is_some()),
                );
                if let Some(ref tombstone) = updated_tombstone {
                    tombstone_guard.invalidate(id);
                    ops.push(tombstone_guard.put_op(tombstone));
                }
                payment_guard.invalidate(id);
                ops.push(payment_guard.remove_op(id));
                if let Some((hash, ref next)) = hash_update {
                    hash_index.pre_evict(&hash);
                    ops.push(PaymentHashIndex::entry_op(&hash, next.as_ref()));
                }
                let op_kind = if updated_tombstone.is_some() {
                    FailStopOperation::TombstoneWrite
                } else {
                    FailStopOperation::RecordDelete
                };
                let armed = fail_stop.arm(op_kind, *id);
                let written = BatchKVStore::write_batch(payment_guard.kv_store(), ops).await;
                armed.observe(written).map_err(|e| {
                    log_error!(
                        payment_guard.logger(),
                        "Removing outbound payment {} failed due to: {}",
                        id,
                        e
                    );
                    if updated_tombstone.is_some() {
                        tombstone_guard.invalidate(id);
                    }
                    payment_guard.invalidate(id);
                    if let Some((hash, _)) = hash_update {
                        hash_index.pre_evict(&hash);
                    }
                    Error::PersistenceFailed
                })?;
                if let Some(tombstone) = updated_tombstone {
                    tombstone_guard.commit_insert(tombstone);
                }
                payment_guard.commit_remove(id);
                if let Some((hash, next)) = hash_update {
                    hash_index.commit_entry(hash, next);
                }
                Ok(())
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn is_cached(&self, id: &PaymentId) -> bool {
        self.0.is_cached(id)
    }
}

/// Bounded LRU store for engine-internal BDK on-chain transaction records (`onchain_tx_records`).
pub(crate) struct OnchainTxStore<L: Deref = Arc<Logger>>(
    DataStore<PaymentDetails, L, KeepLeastRecentlyUsed>,
)
where
    L::Target: LdkLogger;

impl<L: Deref> OnchainTxStore<L>
where
    L::Target: LdkLogger,
{
    pub(crate) fn new(
        objects: Vec<PaymentDetails>,
        cache_policy: KeepLeastRecentlyUsed,
        primary_namespace: String,
        secondary_namespace: String,
        kv_store: Arc<DynStore>,
        logger: L,
    ) -> Self {
        debug_assert!(objects
            .iter()
            .all(|details| matches!(details.kind, PaymentKind::Onchain { .. })));
        Self(DataStore::new(
            objects,
            cache_policy,
            primary_namespace,
            secondary_namespace,
            kv_store,
            logger,
        ))
    }

    pub(crate) async fn get(&self, id: &PaymentId) -> Result<Option<PaymentDetails>, Error> {
        self.0.get(id).await
    }

    pub(crate) async fn get_classified(
        &self,
        id: &PaymentId,
    ) -> Result<Option<PaymentDetails>, DataStoreReadError> {
        self.0.get_classified(id).await
    }

    pub(crate) async fn list_page(
        &self,
        page_token: Option<lightning::util::persist::PageToken>,
    ) -> Result<DataStorePage<PaymentDetails>, Error> {
        self.0.list_page(page_token).await
    }

    pub(crate) async fn insert_or_update(&self, details: PaymentDetails) -> Result<bool, Error> {
        debug_assert!(matches!(details.kind, PaymentKind::Onchain { .. }));
        self.0.insert_or_update(details).await
    }

    pub(crate) async fn mutate<F>(
        &self,
        id: &PaymentId,
        f: F,
    ) -> Result<Option<PaymentDetails>, Error>
    where
        F: FnOnce(Option<&PaymentDetails>) -> Option<PaymentDetails>,
    {
        self.0
            .mutate(id, |existing| {
                f(existing).map(|details| {
                    debug_assert!(matches!(details.kind, PaymentKind::Onchain { .. }));
                    details
                })
            })
            .await
    }

    pub(crate) async fn remove(&self, id: &PaymentId) -> Result<(), Error> {
        self.0.remove(id).await
    }

    pub(crate) async fn write_lock(
        &self,
    ) -> DataStoreWriteGuard<'_, PaymentDetails, L, KeepLeastRecentlyUsed> {
        self.0.write_lock().await
    }

    #[cfg(test)]
    pub(crate) async fn insert(&self, details: PaymentDetails) -> Result<(), Error> {
        debug_assert!(matches!(details.kind, PaymentKind::Onchain { .. }));
        self.0.insert(details).await
    }

    #[cfg(test)]
    pub(crate) async fn update(
        &self,
        update: PaymentDetailsUpdate,
    ) -> Result<DataStoreUpdateResult, Error> {
        self.0.update(update).await
    }
}

impl StorableObjectId for PaymentId {
    fn encode_to_hex_str(&self) -> String {
        hex_utils::to_string(&self.0)
    }

    fn decode_from_hex_str(s: &str) -> Option<Self> {
        hex_utils::to_vec(s)?.try_into().ok().map(PaymentId)
    }
}
impl StorableObject for PaymentDetails {
    type Id = PaymentId;

    fn id(&self) -> Self::Id {
        self.id
    }
}

impl UpdatableObject for PaymentDetails {
    type Update = PaymentDetailsUpdate;

    fn update(&mut self, update: Self::Update) -> bool {
        debug_assert_eq!(
            self.id, update.id,
            "We should only ever override payment data for the same payment id"
        );

        let mut updated = false;

        macro_rules! update_if_necessary {
            ($val:expr, $update:expr) => {
                if $val != $update {
                    $val = $update;
                    updated = true;
                }
            };
        }

        if let Some(hash_opt) = update.hash {
            match self.kind {
                PaymentKind::Bolt12Offer { ref mut hash, .. } => {
                    debug_assert!(
                        hash.is_none() || *hash == hash_opt,
                        "We should never change a payment hash after being initially set"
                    );
                    update_if_necessary!(*hash, hash_opt);
                }
                PaymentKind::Bolt12Refund { ref mut hash, .. } => {
                    debug_assert!(
                        hash.is_none() || *hash == hash_opt,
                        "We should never change a payment hash after being initially set"
                    );
                    update_if_necessary!(*hash, hash_opt);
                }
                _ => {
                    // We can omit updating the hash for BOLT11 payments as the payment hash
                    // will always be known from the beginning.
                }
            }
        }
        if let Some(preimage_opt) = update.preimage {
            match self.kind {
                PaymentKind::Bolt11 {
                    ref mut preimage, ..
                } => {
                    update_if_necessary!(*preimage, preimage_opt)
                }
                PaymentKind::Bolt12Offer {
                    ref mut preimage, ..
                } => {
                    update_if_necessary!(*preimage, preimage_opt)
                }
                PaymentKind::Bolt12Refund {
                    ref mut preimage, ..
                } => {
                    update_if_necessary!(*preimage, preimage_opt)
                }
                PaymentKind::Spontaneous {
                    ref mut preimage, ..
                } => {
                    update_if_necessary!(*preimage, preimage_opt)
                }
                _ => {}
            }
        }

        if let Some(secret_opt) = update.secret {
            match self.kind {
                PaymentKind::Bolt11 { ref mut secret, .. } => {
                    update_if_necessary!(*secret, secret_opt)
                }
                PaymentKind::Bolt12Offer { ref mut secret, .. } => {
                    update_if_necessary!(*secret, secret_opt)
                }
                PaymentKind::Bolt12Refund { ref mut secret, .. } => {
                    update_if_necessary!(*secret, secret_opt)
                }
                _ => {}
            }
        }

        if let Some(amount_opt) = update.amount_msat {
            update_if_necessary!(self.amount_msat, amount_opt);
        }

        if let Some(fee_paid_msat_opt) = update.fee_paid_msat {
            update_if_necessary!(self.fee_paid_msat, fee_paid_msat_opt);
        }

        if let Some(skimmed_fee_msat) = update.counterparty_skimmed_fee_msat {
            match self.kind {
                PaymentKind::Bolt11 {
                    ref mut counterparty_skimmed_fee_msat,
                    ..
                }
                | PaymentKind::Bolt12Offer {
                    ref mut counterparty_skimmed_fee_msat,
                    ..
                } => {
                    update_if_necessary!(*counterparty_skimmed_fee_msat, skimmed_fee_msat);
                }
                _ => debug_assert!(
                    false,
                    "We should only override counterparty_skimmed_fee_msat for invoice payments"
                ),
            }
        }

        if let Some(status) = update.status {
            update_if_necessary!(self.status, status);
        }

        if let Some(confirmation_status) = update.confirmation_status {
            match self.kind {
                PaymentKind::Onchain { ref mut status, .. } => {
                    update_if_necessary!(*status, confirmation_status);
                }
                _ => {}
            }
        }

        if let Some(tx_id) = update.txid {
            match self.kind {
                PaymentKind::Onchain { ref mut txid, .. } => {
                    update_if_necessary!(*txid, tx_id);
                }
                _ => {}
            }
        }

        if let Some(tx_type_update) = update.tx_type {
            match self.kind {
                PaymentKind::Onchain {
                    ref mut tx_type, ..
                } => {
                    if tx_type.is_none() || tx_type_update.is_some() {
                        update_if_necessary!(*tx_type, tx_type_update);
                    }
                }
                _ => {}
            }
        }

        if updated {
            self.latest_update_timestamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or(Duration::from_secs(0))
                .as_secs();
        }

        updated
    }

    fn to_update(&self) -> Self::Update {
        self.into()
    }
}

/// Represents the direction of a payment.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum PaymentDirection {
    /// The payment is inbound.
    Inbound,
    /// The payment is outbound.
    Outbound,
}

impl_writeable_tlv_based_enum!(PaymentDirection,
    (0, Inbound) => {},
    (1, Outbound) => {}
);

/// Represents the current status of a payment.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum PaymentStatus {
    /// The payment is still pending.
    Pending,
    /// The payment succeeded.
    Succeeded,
    /// The payment failed.
    Failed,
}

impl_writeable_tlv_based_enum!(PaymentStatus,
    (0, Pending) => {},
    (2, Succeeded) => {},
    (4, Failed) => {}
);

/// A channel referenced by a [`TransactionType`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Channel {
    /// The `node_id` of the channel counterparty.
    pub counterparty_node_id: PublicKey,
    /// The ID of the channel.
    pub channel_id: ChannelId,
}

impl_writeable_tlv_based!(Channel, {
    (0, counterparty_node_id, required),
    (2, channel_id, required),
});

/// The classification of a [`PaymentKind::Onchain`] transaction: what the channels of this node
/// that took part in it make the transaction out to be.
///
/// Lists the channels involved; a transaction's amount and fee are tracked on the
/// [`PaymentDetails`] itself.
///
/// The classification is written onto the payment when the transaction is observed, and what it
/// is derived from is kept only for a bounded time after the channels that produced the
/// transaction have resolved. The node therefore stops being able to classify transactions of
/// channels it settled long ago: such a transaction, met for the first time after that point, is
/// reported as [`PaymentKind::Onchain`] with no `tx_type` at all. A payment already classified
/// keeps its classification — expiry never takes a label back, it only leaves a later one
/// unwritten.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransactionType {
    /// A funding transaction establishing one or more new channels.
    Funding {
        /// The channels being funded.
        channels: Vec<Channel>,
    },
    /// A transaction cooperatively closing a channel.
    CooperativeClose {
        /// The `node_id` of the channel counterparty.
        counterparty_node_id: PublicKey,
        /// The ID of the channel being closed.
        channel_id: ChannelId,
    },
    /// A transaction force-closing a channel.
    UnilateralClose {
        /// The `node_id` of the channel counterparty.
        counterparty_node_id: PublicKey,
        /// The ID of the channel being force-closed.
        channel_id: ChannelId,
    },
    /// An anchor transaction CPFP fee-bumping a closing transaction.
    AnchorBump {
        /// The `node_id` of the channel counterparty.
        counterparty_node_id: PublicKey,
        /// The ID of the channel whose closing transaction is being fee-bumped.
        channel_id: ChannelId,
    },
    /// A transaction resolving an output spendable by both us and our counterparty.
    Claim {
        /// The `node_id` of the channel counterparty.
        counterparty_node_id: PublicKey,
        /// The ID of the channel from which outputs are being claimed.
        channel_id: ChannelId,
    },
    /// A transaction sweeping spendable outputs to the on-chain wallet.
    Sweep {
        /// The channels from which outputs are being swept, if known.
        channels: Vec<Channel>,
    },
    /// An interactively-negotiated funding transaction: a splice, or (once supported) a V2
    /// dual-funded channel open.
    InteractiveFunding {
        /// The channels participating in the negotiation.
        channels: Vec<Channel>,
    },
}

impl_writeable_tlv_based_enum!(TransactionType,
    (0, Funding) => {
        (0, channels, optional_vec),
    },
    (2, CooperativeClose) => {
        (0, counterparty_node_id, required),
        (2, channel_id, required),
    },
    (4, UnilateralClose) => {
        (0, counterparty_node_id, required),
        (2, channel_id, required),
    },
    (6, AnchorBump) => {
        (0, counterparty_node_id, required),
        (2, channel_id, required),
    },
    (8, Claim) => {
        (0, counterparty_node_id, required),
        (2, channel_id, required),
    },
    (10, Sweep) => {
        (0, channels, optional_vec),
    },
    (12, InteractiveFunding) => {
        (0, channels, optional_vec),
    }
);

/// Represents the kind of a payment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaymentKind {
    /// An on-chain payment.
    ///
    /// Payments of this kind will be considered pending until the respective transaction has
    /// reached [`ANTI_REORG_DELAY`] confirmations on-chain.
    ///
    /// [`ANTI_REORG_DELAY`]: lightning::chain::channelmonitor::ANTI_REORG_DELAY
    Onchain {
        /// The transaction identifier of this payment.
        txid: Txid,
        /// The confirmation status of this payment.
        status: ConfirmationStatus,
        /// The classification of this transaction, if known.
        ///
        /// `None` for plain on-chain sends, for records written by versions of LDK Node that
        /// predate on-chain transaction classification, for transactions of channels opened
        /// before this node began recording what its channels' transactions are, for a
        /// transaction whose channel's report of it could not be recorded, and for a transaction
        /// of a channel that resolved long enough ago for what would classify it to have expired;
        /// see [`TransactionType`].
        tx_type: Option<TransactionType>,
    },
    /// A [BOLT 11] payment.
    ///
    /// [BOLT 11]: https://github.com/lightning/bolts/blob/master/11-payment-encoding.md
    Bolt11 {
        /// The payment hash, i.e., the hash of the `preimage`.
        hash: PaymentHash,
        /// The pre-image used by the payment.
        preimage: Option<PaymentPreimage>,
        /// The secret used by the payment.
        secret: Option<PaymentSecret>,
        /// The value, in thousandths of a satoshi, that was deducted from this payment as an extra
        /// fee taken by our channel counterparty.
        ///
        /// Will only ever be `Some` for inbound payments received via an [bLIP-52 / LSPS 2]
        /// just-in-time channel, and only after the payment is observed; `None` otherwise.
        ///
        /// [bLIP-52 / LSPS 2]: https://github.com/lightning/blips/blob/master/blip-0052.md
        counterparty_skimmed_fee_msat: Option<u64>,
    },
    /// A [BOLT 12] 'offer' payment, i.e., a payment for an [`Offer`].
    ///
    /// [BOLT 12]: https://github.com/lightning/bolts/blob/master/12-offer-encoding.md
    /// [`Offer`]: crate::lightning::offers::offer::Offer
    Bolt12Offer {
        /// The payment hash, i.e., the hash of the `preimage`.
        hash: Option<PaymentHash>,
        /// The pre-image used by the payment.
        preimage: Option<PaymentPreimage>,
        /// The secret used by the payment.
        secret: Option<PaymentSecret>,
        /// The value, in thousandths of a satoshi, that was deducted from this payment as an extra
        /// fee taken by our channel counterparty.
        ///
        /// Will only ever be `Some` for inbound payments received via an [bLIP-52 / LSPS 2]
        /// just-in-time channel, and only after the payment is observed; `None` otherwise.
        ///
        /// This will always be `None` for payments serialized by versions that did not record
        /// BOLT12 LSPS2 fees.
        ///
        /// [bLIP-52 / LSPS 2]: https://github.com/lightning/blips/blob/master/blip-0052.md
        counterparty_skimmed_fee_msat: Option<u64>,
        /// The ID of the offer this payment is for.
        offer_id: OfferId,
        /// The payer note for the payment.
        ///
        /// Truncated to [`PAYER_NOTE_LIMIT`] characters.
        ///
        /// This will always be `None` for payments serialized with version `v0.3.0`.
        ///
        /// [`PAYER_NOTE_LIMIT`]: lightning::offers::invoice_request::PAYER_NOTE_LIMIT
        payer_note: Option<UntrustedString>,
        /// The quantity of an item requested in the offer.
        ///
        /// This will always be `None` for payments serialized with version `v0.3.0`.
        quantity: Option<u64>,
    },
    /// A [BOLT 12] 'refund' payment, i.e., a payment for a [`Refund`].
    ///
    /// [BOLT 12]: https://github.com/lightning/bolts/blob/master/12-offer-encoding.md
    /// [`Refund`]: lightning::offers::refund::Refund
    // TODO: Start setting `payer_note` and `quantity` for inbound refund payments again once
    // LDK v0.4 exposes refund context via `PaymentClaimable`.
    // See https://github.com/lightningdevkit/ldk-node/issues/1023.
    Bolt12Refund {
        /// The payment hash, i.e., the hash of the `preimage`.
        hash: Option<PaymentHash>,
        /// The pre-image used by the payment.
        preimage: Option<PaymentPreimage>,
        /// The secret used by the payment.
        secret: Option<PaymentSecret>,
        /// The payer note for the refund payment.
        ///
        /// Currently only set for outbound refund payments.
        ///
        /// This will always be `None` for payments serialized with version `v0.3.0`.
        payer_note: Option<UntrustedString>,
        /// The quantity of an item that the refund is for.
        ///
        /// Currently only set for outbound refund payments.
        ///
        /// This will always be `None` for payments serialized with version `v0.3.0`.
        quantity: Option<u64>,
    },
    /// A spontaneous ("keysend") payment.
    Spontaneous {
        /// The payment hash, i.e., the hash of the `preimage`.
        hash: PaymentHash,
        /// The pre-image used by the payment.
        preimage: Option<PaymentPreimage>,
    },
}

impl PaymentKind {
    pub(crate) fn is_lightning_payment(&self) -> bool {
        match self {
            Self::Onchain { .. } => false,
            Self::Bolt11 { .. }
            | Self::Bolt12Offer { .. }
            | Self::Bolt12Refund { .. }
            | Self::Spontaneous { .. } => true,
        }
    }

    /// The payment's hash; `None` on chain, and for a BOLT 12 send that has no invoice yet.
    pub fn payment_hash(&self) -> Option<PaymentHash> {
        match self {
            Self::Bolt11 { hash, .. } | Self::Spontaneous { hash, .. } => Some(*hash),
            Self::Bolt12Offer { hash, .. } | Self::Bolt12Refund { hash, .. } => *hash,
            Self::Onchain { .. } => None,
        }
    }
}

impl_writeable_tlv_based_enum!(PaymentKind,
    (0, Onchain) => {
        (0, txid, required),
        (1, tx_type, option),
        (2, status, required),
    },
    (2, Bolt11) => {
        (0, hash, required),
        (1, counterparty_skimmed_fee_msat, option),
        (2, preimage, option),
        (4, secret, option),
    },
    (4, Bolt11) => {
        (0, hash, required),
        (1, counterparty_skimmed_fee_msat, option),
        (2, preimage, option),
        (4, secret, option),
        (6, _legacy_lsps2_parameters, (legacy, LSPS2Parameters,
            |_| Ok(()),
            |_: &PaymentKind| None::<Option<LSPS2Parameters>>
        )),
    },
    (6, Bolt12Offer) => {
        (0, hash, option),
        (1, payer_note, option),
        (2, preimage, option),
        (3, quantity, option),
        (4, secret, option),
        (5, counterparty_skimmed_fee_msat, option),
        (6, offer_id, required),
    },
    (8, Spontaneous) => {
        (0, hash, required),
        (2, preimage, option),
    },
    (10, Bolt12Refund) => {
        (0, hash, option),
        (1, payer_note, option),
        (2, preimage, option),
        (3, quantity, option),
        (4, secret, option),
    }
);

/// Represents the confirmation status of a transaction.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ConfirmationStatus {
    /// The transaction is confirmed in the best chain.
    Confirmed {
        /// The hash of the block in which the transaction was confirmed.
        block_hash: BlockHash,
        /// The height under which the block was confirmed.
        height: u32,
        /// The timestamp, in seconds since start of the UNIX epoch, when this entry was last updated.
        timestamp: u64,
    },
    /// The transaction is unconfirmed.
    Unconfirmed,
}

impl_writeable_tlv_based_enum!(ConfirmationStatus,
    (0, Confirmed) => {
        (0, block_hash, required),
        (2, height, required),
        (4, timestamp, required),
    },
    (2, Unconfirmed) => {},
);

/// Limits applying to how much fee we allow an LSP to deduct from the payment amount.
///
/// See [`LdkChannelConfig::accept_underpaying_htlcs`] for more information.
///
/// [`LdkChannelConfig::accept_underpaying_htlcs`]: lightning::util::config::ChannelConfig::accept_underpaying_htlcs
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct LSPS2Parameters {
    /// The maximal total amount we allow any configured LSP withhold from us when forwarding the
    /// payment.
    pub max_total_opening_fee_msat: Option<u64>,
    /// The maximal proportional fee, in parts-per-million millisatoshi, we allow any configured
    /// LSP withhold from us when forwarding the payment.
    pub max_proportional_opening_fee_ppm_msat: Option<u64>,
    /// The minimum opening fee, in millisatoshi, from the selected LSP offer. For variable-amount
    /// payments, the allowed fee is the greater of this minimum and the proportional fee.
    pub min_opening_fee_msat: u64,
}

impl_writeable_tlv_based!(LSPS2Parameters, {
    (0, max_total_opening_fee_msat, option),
    (2, max_proportional_opening_fee_ppm_msat, option),
    (3, min_opening_fee_msat, (default_value, 0)),
});

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PaymentDetailsUpdate {
    pub id: PaymentId,
    pub hash: Option<Option<PaymentHash>>,
    pub preimage: Option<Option<PaymentPreimage>>,
    pub secret: Option<Option<PaymentSecret>>,
    pub amount_msat: Option<Option<u64>>,
    pub fee_paid_msat: Option<Option<u64>>,
    pub counterparty_skimmed_fee_msat: Option<Option<u64>>,
    pub direction: Option<PaymentDirection>,
    pub status: Option<PaymentStatus>,
    pub confirmation_status: Option<ConfirmationStatus>,
    pub txid: Option<Txid>,
    pub tx_type: Option<Option<TransactionType>>,
    pub emitted_claim_id: Option<PaymentId>,
}

impl PaymentDetailsUpdate {
    pub fn new(id: PaymentId) -> Self {
        Self {
            id,
            hash: None,
            preimage: None,
            secret: None,
            amount_msat: None,
            fee_paid_msat: None,
            counterparty_skimmed_fee_msat: None,
            direction: None,
            status: None,
            confirmation_status: None,
            txid: None,
            tx_type: None,
            emitted_claim_id: None,
        }
    }
}

impl From<&PaymentDetails> for PaymentDetailsUpdate {
    fn from(value: &PaymentDetails) -> Self {
        let (hash, preimage, secret) = match value.kind {
            PaymentKind::Bolt11 {
                hash,
                preimage,
                secret,
                ..
            } => (Some(hash), preimage, secret),
            PaymentKind::Bolt12Offer {
                hash,
                preimage,
                secret,
                ..
            } => (hash, preimage, secret),
            PaymentKind::Bolt12Refund {
                hash,
                preimage,
                secret,
                ..
            } => (hash, preimage, secret),
            PaymentKind::Spontaneous { hash, preimage, .. } => (Some(hash), preimage, None),
            _ => (None, None, None),
        };

        let (confirmation_status, txid, tx_type) = match &value.kind {
            PaymentKind::Onchain {
                status,
                txid,
                tx_type,
            } => (Some(*status), Some(*txid), Some(tx_type.clone())),
            _ => (None, None, None),
        };

        let counterparty_skimmed_fee_msat = match value.kind {
            PaymentKind::Bolt11 {
                counterparty_skimmed_fee_msat,
                ..
            }
            | PaymentKind::Bolt12Offer {
                counterparty_skimmed_fee_msat,
                ..
            } => Some(counterparty_skimmed_fee_msat),
            _ => None,
        };

        Self {
            id: value.id,
            hash: Some(hash),
            preimage: Some(preimage),
            secret: Some(secret),
            amount_msat: Some(value.amount_msat),
            fee_paid_msat: Some(value.fee_paid_msat),
            counterparty_skimmed_fee_msat,
            direction: Some(value.direction),
            status: Some(value.status),
            confirmation_status,
            txid,
            tx_type,
            emitted_claim_id: None,
        }
    }
}

impl StorableObjectUpdate<PaymentDetails> for PaymentDetailsUpdate {
    fn id(&self) -> <PaymentDetails as StorableObject>::Id {
        self.id
    }
}

impl StorableObjectUpdate<StoredPaymentDetails> for PaymentDetailsUpdate {
    fn id(&self) -> <StoredPaymentDetails as StorableObject>::Id {
        self.id
    }
}

#[cfg(test)]
mod tests {
    use lightning::util::ser::{Readable, Writeable};

    use super::*;

    #[test]
    fn pending_bolt11_amount_overflow_remains_writable() {
        let mut payment = PaymentDetails::new(
            PaymentId([42; 32]),
            PaymentKind::Bolt11 {
                hash: PaymentHash([42; 32]),
                preimage: None,
                secret: None,
                counterparty_skimmed_fee_msat: Some(u64::MAX - 50),
            },
            Some(100),
            None,
            PaymentDirection::Inbound,
            PaymentStatus::Pending,
        );
        let mut encoded = Vec::new();
        assert!(
            payment.write(&mut encoded).is_ok(),
            "excessive fees must not prevent persistence"
        );
        let decoded = PaymentDetails::read(&mut encoded.as_slice()).unwrap();
        payment.amount_msat = Some(50);
        assert_eq!(decoded, payment);
        assert_eq!(
            PaymentDetails::read(&mut decoded.encode().as_slice()).unwrap(),
            decoded
        );
    }

    /// We refactored `PaymentDetails` to hold a payment id and moved some required fields into
    /// `PaymentKind`. Here, we keep the old layout available in order test de/ser compatibility.
    #[derive(Clone, Debug, PartialEq, Eq)]
    struct OldPaymentDetails {
        pub hash: PaymentHash,
        pub preimage: Option<PaymentPreimage>,
        pub secret: Option<PaymentSecret>,
        pub amount_msat: Option<u64>,
        pub direction: PaymentDirection,
        pub status: PaymentStatus,
    }

    impl_writeable_tlv_based!(OldPaymentDetails, {
        (0, hash, required),
        (2, preimage, required),
        (4, secret, required),
        (6, amount_msat, required),
        (8, direction, required),
        (10, status, required)
    });

    #[test]
    fn old_payment_details_deser_compat() {
        // We refactored `PaymentDetails` to hold a payment id and moved some required fields into
        // `PaymentKind`. Here, we test compatibility with the old layout.
        let hash = PaymentHash([42u8; 32]);
        let preimage = Some(PaymentPreimage([43u8; 32]));
        let secret = Some(PaymentSecret([44u8; 32]));
        let amount_msat = Some(45_000_000);

        // Test `Bolt11` de/ser
        {
            let old_bolt11_payment = OldPaymentDetails {
                hash,
                preimage,
                secret,
                amount_msat,
                direction: PaymentDirection::Inbound,
                status: PaymentStatus::Pending,
            };

            let old_bolt11_encoded = old_bolt11_payment.encode();
            assert_eq!(
                old_bolt11_payment,
                OldPaymentDetails::read(&mut &*old_bolt11_encoded.clone()).unwrap()
            );

            let bolt11_decoded = PaymentDetails::read(&mut &*old_bolt11_encoded).unwrap();
            let bolt11_reencoded = bolt11_decoded.encode();
            assert_eq!(
                bolt11_decoded,
                PaymentDetails::read(&mut &*bolt11_reencoded).unwrap()
            );

            match bolt11_decoded.kind {
                PaymentKind::Bolt11 {
                    hash: h,
                    preimage: p,
                    secret: s,
                    counterparty_skimmed_fee_msat: c,
                } => {
                    assert_eq!(hash, h);
                    assert_eq!(preimage, p);
                    assert_eq!(secret, s);
                    assert_eq!(None, c);
                }
                _ => {
                    panic!("Unexpected kind!");
                }
            }
        }

        // Test `Spontaneous` de/ser
        {
            let old_spontaneous_payment = OldPaymentDetails {
                hash,
                preimage,
                secret: None,
                amount_msat,
                direction: PaymentDirection::Inbound,
                status: PaymentStatus::Pending,
            };

            let old_spontaneous_encoded = old_spontaneous_payment.encode();
            assert_eq!(
                old_spontaneous_payment,
                OldPaymentDetails::read(&mut &*old_spontaneous_encoded.clone()).unwrap()
            );

            let spontaneous_decoded = PaymentDetails::read(&mut &*old_spontaneous_encoded).unwrap();
            let spontaneous_reencoded = spontaneous_decoded.encode();
            assert_eq!(
                spontaneous_decoded,
                PaymentDetails::read(&mut &*spontaneous_reencoded).unwrap()
            );

            match spontaneous_decoded.kind {
                PaymentKind::Spontaneous {
                    hash: h,
                    preimage: p,
                } => {
                    assert_eq!(hash, h);
                    assert_eq!(preimage, p);
                }
                _ => {
                    panic!("Unexpected kind!");
                }
            }
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct OldOnchainKind {
        txid: Txid,
        status: ConfirmationStatus,
    }

    impl_writeable_tlv_based!(OldOnchainKind, {
        (0, txid, required),
        (2, status, required),
    });

    #[test]
    fn onchain_tx_type_deser_compat() {
        use std::str::FromStr;

        use bitcoin::hashes::Hash;

        let txid = Txid::from_byte_array([7u8; 32]);
        let status = ConfirmationStatus::Unconfirmed;

        // An `Onchain` record written before `tx_type` existed (only txid + status) must read back
        // with `tx_type: None`.
        let old = OldOnchainKind { txid, status };
        let mut on_disk = Vec::new();
        0u8.write(&mut on_disk).unwrap(); // the `Onchain` enum discriminant
        on_disk.extend_from_slice(&old.encode());
        match PaymentKind::read(&mut &*on_disk).unwrap() {
            PaymentKind::Onchain {
                txid: t,
                status: s,
                tx_type,
            } => {
                assert_eq!(t, txid);
                assert_eq!(s, status);
                assert_eq!(tx_type, None);
            }
            other => panic!("Unexpected kind: {:?}", other),
        }

        // A populated `tx_type` round-trips.
        let kind = PaymentKind::Onchain {
            txid,
            status,
            tx_type: Some(TransactionType::InteractiveFunding {
                channels: vec![Channel {
                    counterparty_node_id: PublicKey::from_str(
                        "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
                    )
                    .unwrap(),
                    channel_id: ChannelId([3u8; 32]),
                }],
            }),
        };
        assert_eq!(kind, PaymentKind::read(&mut &*kind.encode()).unwrap());
    }

    #[test]
    fn known_onchain_tx_type_survives_unknown_update() {
        use std::str::FromStr;

        use bitcoin::hashes::Hash;

        let txid = Txid::from_byte_array([8u8; 32]);
        let payment_id = PaymentId(txid.to_byte_array());
        let pubkey = PublicKey::from_str(
            "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
        )
        .unwrap();
        let tx_type = TransactionType::CooperativeClose {
            counterparty_node_id: pubkey,
            channel_id: ChannelId([4u8; 32]),
        };
        let mut classified = PaymentDetails::new(
            payment_id,
            PaymentKind::Onchain {
                txid,
                status: ConfirmationStatus::Unconfirmed,
                tx_type: Some(tx_type.clone()),
            },
            Some(1_000),
            Some(100),
            PaymentDirection::Inbound,
            PaymentStatus::Pending,
        );
        let wallet_sync_update = PaymentDetails::new(
            payment_id,
            PaymentKind::Onchain {
                txid,
                status: ConfirmationStatus::Confirmed {
                    block_hash: BlockHash::from_byte_array([9u8; 32]),
                    height: 42,
                    timestamp: 123,
                },
                tx_type: None,
            },
            Some(1_000),
            Some(100),
            PaymentDirection::Inbound,
            PaymentStatus::Pending,
        );

        assert!(classified.update(PaymentDetailsUpdate::from(&wallet_sync_update)));
        match classified.kind {
            PaymentKind::Onchain {
                status,
                tx_type: Some(updated_tx_type),
                ..
            } => {
                assert!(matches!(
                    status,
                    ConfirmationStatus::Confirmed { height: 42, .. }
                ));
                assert_eq!(updated_tx_type, tx_type);
            }
            other => panic!("Unexpected payment kind: {:?}", other),
        }
    }

    #[test]
    fn inbound_bolt12_offer_payments_can_be_failed() {
        let payment_id = PaymentId([41; 32]);
        let hash = PaymentHash([42; 32]);
        let mut payment = PaymentDetails::new(
            payment_id,
            PaymentKind::Bolt12Offer {
                hash: Some(hash),
                preimage: None,
                secret: None,
                counterparty_skimmed_fee_msat: None,
                offer_id: OfferId([43; 32]),
                payer_note: None,
                quantity: None,
            },
            Some(100_000),
            None,
            PaymentDirection::Inbound,
            PaymentStatus::Pending,
        );

        payment.update(PaymentDetailsUpdate {
            hash: Some(Some(hash)),
            status: Some(PaymentStatus::Failed),
            ..PaymentDetailsUpdate::new(payment_id)
        });

        assert_eq!(payment.status, PaymentStatus::Failed);
    }

    #[test]
    fn inbound_bolt12_refunds_can_be_failed() {
        let payment_id = PaymentId([41; 32]);
        let hash = PaymentHash([42; 32]);
        let mut payment = PaymentDetails::new(
            payment_id,
            PaymentKind::Bolt12Refund {
                hash: Some(hash),
                preimage: None,
                secret: None,
                payer_note: None,
                quantity: None,
            },
            Some(100_000),
            None,
            PaymentDirection::Inbound,
            PaymentStatus::Pending,
        );

        payment.update(PaymentDetailsUpdate {
            hash: Some(Some(hash)),
            status: Some(PaymentStatus::Failed),
            ..PaymentDetailsUpdate::new(payment_id)
        });

        assert_eq!(payment.status, PaymentStatus::Failed);
    }

    #[test]
    fn bolt12_offer_records_counterparty_skimmed_fee() {
        let payment_id = PaymentId([41; 32]);
        let mut payment = PaymentDetails::new(
            payment_id,
            PaymentKind::Bolt12Offer {
                hash: Some(PaymentHash([42; 32])),
                preimage: None,
                secret: None,
                counterparty_skimmed_fee_msat: None,
                offer_id: OfferId([43; 32]),
                payer_note: None,
                quantity: None,
            },
            Some(100_000),
            None,
            PaymentDirection::Inbound,
            PaymentStatus::Pending,
        );

        assert!(payment.update(PaymentDetailsUpdate {
            counterparty_skimmed_fee_msat: Some(Some(1_000)),
            ..PaymentDetailsUpdate::new(payment_id)
        }));
        assert!(matches!(
            payment.kind,
            PaymentKind::Bolt12Offer {
                counterparty_skimmed_fee_msat: Some(1_000),
                ..
            }
        ));
        let encoded = payment.encode();
        assert_eq!(payment, PaymentDetails::read(&mut &*encoded).unwrap());
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct LegacyLSPS2Parameters {
        max_total_opening_fee_msat: Option<u64>,
        max_proportional_opening_fee_ppm_msat: Option<u64>,
    }

    impl_writeable_tlv_based!(LegacyLSPS2Parameters, {
        (0, max_total_opening_fee_msat, option),
        (2, max_proportional_opening_fee_ppm_msat, option),
    });

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct LegacyBolt11JitKind {
        hash: PaymentHash,
        counterparty_skimmed_fee_msat: Option<u64>,
        preimage: Option<PaymentPreimage>,
        secret: Option<PaymentSecret>,
        lsp_fee_limits: LegacyLSPS2Parameters,
    }

    impl_writeable_tlv_based!(LegacyBolt11JitKind, {
        (0, hash, required),
        (1, counterparty_skimmed_fee_msat, option),
        (2, preimage, option),
        (4, secret, option),
        (6, lsp_fee_limits, required),
    });

    #[test]
    fn legacy_bolt11_jit_kind_decodes_as_bolt11() {
        let hash = PaymentHash([42u8; 32]);
        let preimage = Some(PaymentPreimage([43u8; 32]));
        let secret = Some(PaymentSecret([44u8; 32]));
        let counterparty_skimmed_fee_msat = Some(7_777u64);
        let lsp_fee_limits = LegacyLSPS2Parameters {
            max_total_opening_fee_msat: Some(46_000),
            max_proportional_opening_fee_ppm_msat: Some(47_000),
        };

        let legacy = LegacyBolt11JitKind {
            hash,
            counterparty_skimmed_fee_msat,
            preimage,
            secret,
            lsp_fee_limits,
        };
        let legacy_encoded = legacy.encode();
        assert_eq!(
            legacy,
            LegacyBolt11JitKind::read(&mut &*legacy_encoded.clone()).unwrap()
        );

        let mut on_disk = Vec::with_capacity(legacy_encoded.len() + 1);
        4u8.write(&mut on_disk).unwrap();
        on_disk.extend_from_slice(&legacy_encoded);

        let decoded = PaymentKind::read(&mut &*on_disk).unwrap();

        match decoded {
            PaymentKind::Bolt11 {
                hash: h,
                preimage: p,
                secret: s,
                counterparty_skimmed_fee_msat: c,
            } => {
                assert_eq!(hash, h);
                assert_eq!(preimage, p);
                assert_eq!(secret, s);
                assert_eq!(counterparty_skimmed_fee_msat, c);
            }
            other => panic!("Expected Bolt11, got {:?}", other),
        }

        let reencoded = decoded.encode();
        assert_eq!(reencoded[0], 2);
        assert_eq!(decoded, PaymentKind::read(&mut &*reencoded).unwrap());
    }
}

#[cfg(test)]
mod bounded_cache_tests {
    use std::num::NonZeroUsize;
    use std::sync::Arc;

    use lightning::util::test_utils::TestLogger;

    use super::*;
    use crate::config::PAYMENT_CACHE_CAPACITY;
    use crate::data_store::{DataStore, DataStoreUpdateResult, KeepLeastRecentlyUsed};
    use crate::io::test_utils::InMemoryStore;
    use crate::io::{
        LIGHTNING_PAYMENT_PERSISTENCE_PRIMARY_NAMESPACE,
        LIGHTNING_PAYMENT_PERSISTENCE_SECONDARY_NAMESPACE,
    };
    use crate::types::{DynStore, DynStoreWrapper};

    type BoundedPaymentStore = DataStore<PaymentDetails, Arc<TestLogger>, KeepLeastRecentlyUsed>;

    fn new_bounded_payment_store(capacity: usize) -> BoundedPaymentStore {
        let kv_store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
        DataStore::new(
            Vec::new(),
            KeepLeastRecentlyUsed::new(NonZeroUsize::new(capacity).unwrap()),
            LIGHTNING_PAYMENT_PERSISTENCE_PRIMARY_NAMESPACE.to_string(),
            LIGHTNING_PAYMENT_PERSISTENCE_SECONDARY_NAMESPACE.to_string(),
            kv_store,
            Arc::new(TestLogger::new()),
        )
    }

    fn bolt11_payment(seed: u8) -> PaymentDetails {
        PaymentDetails::new(
            PaymentId([seed; 32]),
            PaymentKind::Bolt11 {
                hash: PaymentHash([seed; 32]),
                preimage: Some(PaymentPreimage([seed.wrapping_add(1); 32])),
                secret: Some(PaymentSecret([seed.wrapping_add(2); 32])),
                counterparty_skimmed_fee_msat: Some(seed as u64 * 7),
            },
            Some(seed as u64 * 1_000),
            Some(seed as u64 * 3),
            PaymentDirection::Outbound,
            PaymentStatus::Succeeded,
        )
    }

    #[test]
    fn a_record_names_a_failure_only_for_a_failed_outbound_lightning_payment() {
        let reason = Some(PaymentFailureReason::RouteNotFound);
        let record = |direction, status, attempt| {
            let mut details = bolt11_payment(9);
            details.direction = direction;
            details.status = status;
            let stored = StoredPaymentDetails {
                attempt,
                failure_reason: reason,
                ..StoredPaymentDetails::new_unemitted(details)
            };
            PaymentRecord::from(stored).failure
        };
        use PaymentDirection::{Inbound, Outbound};
        use PaymentStatus::{Failed, Pending, Succeeded};
        assert_eq!(
            record(Outbound, Failed, Some(2)),
            Some(FailureProvenance::Recorded(reason))
        );
        assert_eq!(
            record(Outbound, Failed, None),
            Some(FailureProvenance::Legacy)
        );
        assert_eq!(record(Outbound, Pending, Some(2)), None);
        assert_eq!(record(Outbound, Succeeded, Some(2)), None);
        assert_eq!(record(Inbound, Failed, Some(2)), None);

        let mut onchain = bolt11_payment(9);
        onchain.kind = PaymentKind::Onchain {
            txid: <bitcoin::Txid as bitcoin::hashes::Hash>::from_byte_array([9; 32]),
            status: ConfirmationStatus::Unconfirmed,
            tx_type: None,
        };
        onchain.status = Failed;
        let stored = StoredPaymentDetails {
            attempt: Some(0),
            ..StoredPaymentDetails::new_unemitted(onchain)
        };
        assert_eq!(PaymentRecord::from(stored).failure, None);
    }

    #[tokio::test]
    async fn evicted_payments_survive_a_round_trip_through_the_store() {
        // A bounded store hands back objects it deserialized rather than ones it kept, so every
        // field a payment carries has to survive being written out and read back.
        let data_store = new_bounded_payment_store(2);

        let payments: Vec<PaymentDetails> = (1..=10u8).map(bolt11_payment).collect();
        for payment in &payments {
            data_store.insert(payment.clone()).await.unwrap();
        }
        assert_eq!(2, data_store.cached_len());

        for payment in &payments {
            assert_eq!(
                Some(payment.clone()),
                data_store.get(&payment.id).await.unwrap()
            );
        }
    }

    #[tokio::test]
    async fn updating_an_evicted_payment_preserves_the_fields_it_omits() {
        // This is the failure mode a bounded cache invites: the wallet builds a partial
        // `PaymentDetails` from a transaction and merges it in, and a payment that happens to have
        // been evicted must not lose the fields only the merge target knows about.
        let data_store = new_bounded_payment_store(1);

        let mut stored = bolt11_payment(1);
        stored.fee_paid_msat = Some(4_242);
        data_store.insert(stored.clone()).await.unwrap();

        // Push it out of the cache.
        data_store.insert(bolt11_payment(2)).await.unwrap();

        let mut update = PaymentDetailsUpdate::new(stored.id);
        update.status = Some(PaymentStatus::Failed);
        assert_eq!(
            Ok(DataStoreUpdateResult::Updated),
            data_store.update(update).await
        );

        let updated = data_store.get(&stored.id).await.unwrap().unwrap();
        assert_eq!(PaymentStatus::Failed, updated.status);
        assert_eq!(Some(4_242), updated.fee_paid_msat);
        assert_eq!(stored.kind, updated.kind);
        assert_eq!(stored.amount_msat, updated.amount_msat);
    }

    #[tokio::test]
    async fn listing_covers_payments_the_cache_cannot_hold() {
        let data_store = new_bounded_payment_store(3);

        let payments: Vec<PaymentDetails> = (1..=60u8).map(bolt11_payment).collect();
        for payment in &payments {
            data_store.insert(payment.clone()).await.unwrap();
        }
        assert_eq!(3, data_store.cached_len());

        let mut listed = Vec::new();
        let mut page_token = None;
        loop {
            let page = data_store.list_page(page_token).await.unwrap();
            listed.extend(page.objects);
            match page.next_page_token {
                Some(token) => page_token = Some(token),
                None => break,
            }
        }

        let mut expected = payments;
        expected.reverse();
        assert_eq!(expected, listed);
        // Listing the whole history must not have displaced the cache.
        assert_eq!(3, data_store.cached_len());
    }

    #[tokio::test]
    async fn the_cache_stays_within_its_capacity() {
        let capacity = 16;
        let data_store = new_bounded_payment_store(capacity);

        for seed in 1..=200u8 {
            data_store.insert(bolt11_payment(seed)).await.unwrap();
            assert!(data_store.cached_len() <= capacity);
        }
        assert_eq!(capacity, data_store.cached_len());
    }

    #[test]
    fn payment_cache_capacity_is_sane() {
        // Small enough to bound memory at well under a megabyte, large enough to cover the recent
        // payments a node actually works with.
        assert!(PAYMENT_CACHE_CAPACITY.get() >= 100);
        assert!(PAYMENT_CACHE_CAPACITY.get() <= 10_000);
    }

    #[tokio::test]
    async fn stored_payment_details_tlv_roundtrip_compat_and_write_preservation() {
        use std::future::Future;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use lightning::util::persist::{KVStore, PaginatedKVStore, PaginatedListResponse};

        #[derive(Clone)]
        struct CountingStore {
            inner: Arc<InMemoryStore>,
            reads: Arc<AtomicUsize>,
        }

        impl KVStore for CountingStore {
            fn read(
                &self,
                primary_namespace: &str,
                secondary_namespace: &str,
                key: &str,
            ) -> impl Future<Output = Result<Vec<u8>, lightning::io::Error>> + Send + 'static
            {
                self.reads.fetch_add(1, Ordering::SeqCst);
                self.inner.read(primary_namespace, secondary_namespace, key)
            }

            fn write(
                &self,
                primary_namespace: &str,
                secondary_namespace: &str,
                key: &str,
                buf: Vec<u8>,
            ) -> impl Future<Output = Result<(), lightning::io::Error>> + Send + 'static
            {
                self.inner
                    .write(primary_namespace, secondary_namespace, key, buf)
            }

            fn remove(
                &self,
                primary_namespace: &str,
                secondary_namespace: &str,
                key: &str,
                lazy: bool,
            ) -> impl Future<Output = Result<(), lightning::io::Error>> + Send + 'static
            {
                self.inner
                    .remove(primary_namespace, secondary_namespace, key, lazy)
            }

            fn list(
                &self,
                primary_namespace: &str,
                secondary_namespace: &str,
            ) -> impl Future<Output = Result<Vec<String>, lightning::io::Error>> + Send + 'static
            {
                self.inner.list(primary_namespace, secondary_namespace)
            }
        }

        impl PaginatedKVStore for CountingStore {
            fn list_paginated(
                &self,
                primary_namespace: &str,
                secondary_namespace: &str,
                page_token: Option<lightning::util::persist::PageToken>,
            ) -> impl Future<Output = Result<PaginatedListResponse, lightning::io::Error>> + Send + 'static
            {
                self.inner
                    .list_paginated(primary_namespace, secondary_namespace, page_token)
            }
        }

        impl crate::io::BatchKVStore for CountingStore {
            fn write_batch(
                &self,
                ops: Vec<crate::io::BatchOp>,
            ) -> impl Future<Output = lightning::io::Result<()>> + Send + 'static {
                self.inner.write_batch(ops)
            }
        }

        let mut pending_inbound = bolt11_payment(5);
        pending_inbound.direction = PaymentDirection::Inbound;
        pending_inbound.status = PaymentStatus::Pending;

        let unemitted = StoredPaymentDetails::new_unemitted(pending_inbound.clone());
        assert_eq!(unemitted.encode(), pending_inbound.encode());
        let decoded_pending =
            StoredPaymentDetails::read(&mut unemitted.encode().as_slice()).unwrap();
        assert_eq!(decoded_pending, unemitted);

        let mut succeeded_inbound = pending_inbound;
        succeeded_inbound.status = PaymentStatus::Succeeded;
        let claim_1 = PaymentId([0x41; 32]);
        let claim_2 = PaymentId([0x42; 32]);
        let stored_multi = StoredPaymentDetails {
            details: succeeded_inbound.clone(),
            emitted_claim_ids: vec![claim_1, claim_2],
            attempt: Some(3),
            failure_reason: Some(PaymentFailureReason::RouteNotFound),
        };
        let encoded_multi = stored_multi.encode();
        assert_eq!(
            StoredPaymentDetails::read(&mut encoded_multi.as_slice()).unwrap(),
            stored_multi
        );

        let reads = Arc::new(AtomicUsize::new(0));
        let kv_store: Arc<DynStore> = Arc::new(DynStoreWrapper(CountingStore {
            inner: Arc::new(InMemoryStore::new()),
            reads: Arc::clone(&reads),
        }));
        let store = PaymentStore::new(
            Vec::new(),
            KeepLeastRecentlyUsed::new(NonZeroUsize::new(8).unwrap()),
            LIGHTNING_PAYMENT_PERSISTENCE_PRIMARY_NAMESPACE.to_string(),
            LIGHTNING_PAYMENT_PERSISTENCE_SECONDARY_NAMESPACE.to_string(),
            kv_store,
            Arc::new(TestLogger::new()),
        );

        let outbound = bolt11_payment(9);
        assert_eq!(outbound.direction, PaymentDirection::Outbound);
        reads.store(0, Ordering::SeqCst);
        store.insert(outbound.clone()).await.unwrap();
        assert_eq!(reads.load(Ordering::SeqCst), 0);

        store.insert_stored(stored_multi.clone()).await.unwrap();

        let mut no_claim_update = PaymentDetailsUpdate::new(succeeded_inbound.id);
        no_claim_update.amount_msat = Some(Some(9_999));
        assert_eq!(
            store.update(no_claim_update).await.unwrap(),
            DataStoreUpdateResult::Updated
        );
        assert_eq!(
            store
                .get_stored(&succeeded_inbound.id)
                .await
                .unwrap()
                .unwrap()
                .emitted_claim_ids,
            vec![claim_1, claim_2]
        );

        store
            .mutate(&succeeded_inbound.id, |existing| {
                let mut d = existing?.clone();
                d.amount_msat = Some(7_777);
                Some(d)
            })
            .await
            .unwrap();
        assert_eq!(
            store
                .get_stored(&succeeded_inbound.id)
                .await
                .unwrap()
                .unwrap()
                .emitted_claim_ids,
            vec![claim_1, claim_2]
        );

        let mut overwrite_inbound = succeeded_inbound.clone();
        overwrite_inbound.amount_msat = Some(6_666);
        store.insert(overwrite_inbound).await.unwrap();
        assert_eq!(
            store
                .get_stored(&succeeded_inbound.id)
                .await
                .unwrap()
                .unwrap()
                .emitted_claim_ids,
            vec![claim_1, claim_2]
        );

        let mut claim_only_update = PaymentDetailsUpdate::new(succeeded_inbound.id);
        let claim_3 = PaymentId([0x43; 32]);
        claim_only_update.emitted_claim_id = Some(claim_3);
        assert_eq!(
            store.update(claim_only_update).await.unwrap(),
            DataStoreUpdateResult::Updated
        );
        assert_eq!(
            store
                .get_stored(&succeeded_inbound.id)
                .await
                .unwrap()
                .unwrap()
                .emitted_claim_ids,
            vec![claim_1, claim_2, claim_3]
        );
    }
}
