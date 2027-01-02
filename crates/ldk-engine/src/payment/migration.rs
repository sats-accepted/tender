// This file is Copyright its original authors, visible in version control history.
//
// This file is licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. You may not use this file except in
// accordance with one or both of these licenses.

//! Spec 04, Key layout and schema versioning: codec and namespaces of the schema 6 to 7 payment
//! store migration.

use lightning::events::PaymentFailureReason;
use lightning::ln::channelmanager::PaymentId;
use lightning::ln::msgs::DecodeError;
use lightning::util::ser::{Readable, Writeable};
use lightning_types::payment::PaymentHash;

use crate::payment::hash_index::is_qualifying_inbound_bolt11_claim;
pub use crate::payment::hash_index::{
    replaces_indexed_send, PaymentHashEntry, PaymentHashEntryDecodeError,
    PAYMENT_HASH_INDEX_RECORD_VERSION,
};
use crate::payment::store::StoredPaymentDetails;
use crate::payment::{PaymentDirection, PaymentStatus};

/// Primary namespace for Lightning payment records (`tender / payments`).
pub const LIGHTNING_PAYMENT_PERSISTENCE_PRIMARY_NAMESPACE: &str = "tender";
/// Secondary namespace for Lightning payment records (`tender / payments`).
pub const LIGHTNING_PAYMENT_PERSISTENCE_SECONDARY_NAMESPACE: &str = "payments";

/// Primary namespace for the bidirectional Lightning payment-hash index (`tender / payment_hashes`).
pub const PAYMENT_HASH_INDEX_PRIMARY_NAMESPACE: &str = "tender";
/// Secondary namespace for the bidirectional Lightning payment-hash index (`tender / payment_hashes`).
pub const PAYMENT_HASH_INDEX_SECONDARY_NAMESPACE: &str = "payment_hashes";

/// Primary namespace for BDK on-chain transaction records (`onchain_tx_records / ""`).
pub const ONCHAIN_TX_RECORDS_PRIMARY_NAMESPACE: &str = "onchain_tx_records";
/// Secondary namespace for BDK on-chain transaction records (`onchain_tx_records / ""`).
pub const ONCHAIN_TX_RECORDS_SECONDARY_NAMESPACE: &str = "";

/// Why a legacy `payments / "" / <id>` record cannot be decoded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StoredPaymentDecodeError {
    /// The bytes hold no payment record.
    Invalid(DecodeError),
    /// This many bytes follow the record.
    TrailingBytes(usize),
}

/// A decoded legacy `payments / "" / <id>` record inspected during schema v6 -> v7 migration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedStoredPayment(StoredPaymentDetails);

impl DecodedStoredPayment {
    /// Decodes a length-prefixed LDK `StoredPaymentDetails` TLV blob that fills `bytes`.
    pub fn decode(bytes: &[u8]) -> Result<Self, StoredPaymentDecodeError> {
        let mut rest = bytes;
        let stored =
            StoredPaymentDetails::read(&mut rest).map_err(StoredPaymentDecodeError::Invalid)?;
        match rest.len() {
            0 => Ok(Self(stored)),
            count => Err(StoredPaymentDecodeError::TrailingBytes(count)),
        }
    }

    /// Re-encodes this payment record into its LDK TLV representation.
    pub fn encode(&self) -> Vec<u8> {
        self.0.encode()
    }

    /// Returns the record's payment ID.
    pub fn id(&self) -> PaymentId {
        self.0.details.id
    }

    /// Returns `true` when this record is a Lightning payment rather than an on-chain tx record.
    pub fn is_lightning(&self) -> bool {
        self.0.details.kind.is_lightning_payment()
    }

    /// Returns the record's direction.
    pub fn direction(&self) -> PaymentDirection {
        self.0.details.direction
    }

    /// Returns the record's status.
    pub fn status(&self) -> PaymentStatus {
        self.0.details.status
    }

    /// Returns the record's payment hash when its kind carries one.
    pub fn payment_hash(&self) -> Option<PaymentHash> {
        self.0.details.kind.payment_hash()
    }

    /// Returns the recorded outbound attempt number (`None` for pre-v0.8 legacy records).
    pub fn attempt(&self) -> Option<u32> {
        self.0.attempt
    }

    /// Returns `true` if this record satisfies the qualifying inbound BOLT 11 `Claimed` predicate.
    pub fn is_qualifying_inbound_bolt11_claim(&self, payment_hash: &PaymentHash) -> bool {
        is_qualifying_inbound_bolt11_claim(&self.0.details, payment_hash)
    }

    /// Merges a legacy `tender / sends / <hash>` failure reason into a legacy failed outbound
    /// Lightning record (`attempt == None`), setting `attempt = Some(0)` so `PaymentRecord`
    /// reports [`crate::payment::FailureProvenance::Recorded`].
    ///
    /// Returns `true` iff the strict four-part merge predicate matched and the record was mutated.
    pub fn apply_legacy_send_failure(&mut self, reason: Option<PaymentFailureReason>) -> bool {
        let matches = self.0.details.direction == PaymentDirection::Outbound
            && self.0.details.kind.is_lightning_payment()
            && self.0.details.status == PaymentStatus::Failed
            && self.0.attempt.is_none();
        if !matches {
            return false;
        }
        self.0.attempt = Some(0);
        self.0.failure_reason = reason;
        true
    }
}

#[cfg(test)]
mod tests {
    use bitcoin::hashes::Hash;
    use bitcoin::Txid;
    use lightning::util::ser::Writeable;
    use lightning::write_tlv_fields;

    use super::*;
    use crate::payment::store::StoredPaymentDetails;
    use crate::payment::{
        ConfirmationStatus, FailureProvenance, PaymentDetails, PaymentKind, PaymentRecord,
    };

    fn bolt11_payment(
        id: PaymentId,
        hash: PaymentHash,
        direction: PaymentDirection,
        status: PaymentStatus,
    ) -> PaymentDetails {
        PaymentDetails {
            id,
            kind: PaymentKind::Bolt11 {
                hash,
                preimage: None,
                secret: None,
                counterparty_skimmed_fee_msat: None,
            },
            amount_msat: Some(10_000),
            fee_paid_msat: None,
            direction,
            status,
            latest_update_timestamp: 1_700_000_000,
        }
    }

    #[test]
    fn onchain_payment_details_and_stored_payment_details_are_wire_identical() {
        let details = PaymentDetails {
            id: PaymentId([0x44; 32]),
            kind: PaymentKind::Onchain {
                txid: Txid::from_byte_array([0x55; 32]),
                status: ConfirmationStatus::Unconfirmed,
                tx_type: None,
            },
            amount_msat: Some(50_000_000),
            fee_paid_msat: Some(500_000),
            direction: PaymentDirection::Inbound,
            status: PaymentStatus::Pending,
            latest_update_timestamp: 1_700_000_001,
        };
        let stored = StoredPaymentDetails::new_unemitted(details.clone());
        let raw_details = details.encode();
        let raw_stored = stored.encode();
        assert_eq!(raw_details, raw_stored);

        let decoded_details = PaymentDetails::read(&mut &raw_stored[..]).unwrap();
        assert_eq!(decoded_details, details);
        let decoded_migrated = DecodedStoredPayment::decode(&raw_stored).unwrap();
        assert!(!decoded_migrated.is_lightning());
        assert_eq!(decoded_migrated.payment_hash(), None);
    }

    #[test]
    fn apply_legacy_send_failure_enforces_four_part_predicate() {
        let hash = PaymentHash([0x12; 32]);
        let id = PaymentId(hash.0);

        // Matching legacy failed outbound BOLT 11 (attempt == None).
        let stored = StoredPaymentDetails::new_unemitted(bolt11_payment(
            id,
            hash,
            PaymentDirection::Outbound,
            PaymentStatus::Failed,
        ));
        let mut decoded = DecodedStoredPayment::decode(&stored.encode()).unwrap();
        assert!(decoded.apply_legacy_send_failure(Some(PaymentFailureReason::RouteNotFound)));
        assert_eq!(decoded.attempt(), Some(0));
        let redecoded = StoredPaymentDetails::read(&mut &decoded.encode()[..]).unwrap();
        let record = PaymentRecord::from(redecoded);
        assert_eq!(
            record.failure,
            Some(FailureProvenance::Recorded(Some(
                PaymentFailureReason::RouteNotFound
            )))
        );

        // Already-numbered attempt is untouched.
        let numbered = StoredPaymentDetails::new_attempt(
            bolt11_payment(id, hash, PaymentDirection::Outbound, PaymentStatus::Failed),
            2,
        );
        let mut decoded_num = DecodedStoredPayment::decode(&numbered.encode()).unwrap();
        assert!(!decoded_num.apply_legacy_send_failure(Some(PaymentFailureReason::RouteNotFound)));
        assert_eq!(decoded_num.attempt(), Some(2));

        // Non-Failed outbound, Inbound, and Onchain are all refused.
        for non_matching in [
            bolt11_payment(id, hash, PaymentDirection::Outbound, PaymentStatus::Pending),
            bolt11_payment(
                id,
                hash,
                PaymentDirection::Outbound,
                PaymentStatus::Succeeded,
            ),
            bolt11_payment(id, hash, PaymentDirection::Inbound, PaymentStatus::Failed),
            PaymentDetails {
                id,
                kind: PaymentKind::Onchain {
                    txid: Txid::from_byte_array([0x99; 32]),
                    status: ConfirmationStatus::Unconfirmed,
                    tx_type: None,
                },
                amount_msat: Some(1_000),
                fee_paid_msat: None,
                direction: PaymentDirection::Outbound,
                status: PaymentStatus::Failed,
                latest_update_timestamp: 1_700_000_002,
            },
        ] {
            let raw = StoredPaymentDetails::new_unemitted(non_matching).encode();
            let mut decoded_other = DecodedStoredPayment::decode(&raw).unwrap();
            assert!(!decoded_other
                .apply_legacy_send_failure(Some(PaymentFailureReason::RetriesExhausted)));
            assert_eq!(decoded_other.attempt(), None);
        }
    }

    #[test]
    fn a_record_followed_by_more_bytes_is_refused() {
        let hash = PaymentHash([0x78; 32]);
        let mut bytes = bolt11_payment(
            PaymentId(hash.0),
            hash,
            PaymentDirection::Outbound,
            PaymentStatus::Succeeded,
        )
        .encode();
        assert!(DecodedStoredPayment::decode(&bytes).is_ok());
        bytes.extend([0, 0]);
        assert_eq!(
            DecodedStoredPayment::decode(&bytes),
            Err(StoredPaymentDecodeError::TrailingBytes(2))
        );
        assert_eq!(
            DecodedStoredPayment::decode(&bytes[..4]),
            Err(StoredPaymentDecodeError::Invalid(DecodeError::ShortRead))
        );
    }

    #[test]
    fn a_record_without_a_timestamp_encodes_the_same_on_every_run() {
        let hash = PaymentHash([0x79; 32]);
        let mut expected = bolt11_payment(
            PaymentId(hash.0),
            hash,
            PaymentDirection::Outbound,
            PaymentStatus::Failed,
        );
        let mut untimed = Vec::new();
        (|| -> Result<(), lightning::io::Error> {
            write_tlv_fields!(&mut untimed, {
                (0, expected.id, required),
                (2, None::<Option<lightning_types::payment::PaymentPreimage>>, required),
                (3, expected.kind, required),
                (4, None::<Option<lightning_types::payment::PaymentSecret>>, required),
                (6, expected.amount_msat, required),
                (8, expected.direction, required),
                (10, expected.status, required)
            });
            Ok(())
        })()
        .unwrap();

        expected.latest_update_timestamp = 0;
        assert_eq!(
            DecodedStoredPayment::decode(&untimed).unwrap().encode(),
            expected.encode()
        );
    }

    #[test]
    fn decoded_stored_payment_accepts_unknown_odd_tlv() {
        let hash = PaymentHash([0x77; 32]);
        let details = bolt11_payment(
            PaymentId(hash.0),
            hash,
            PaymentDirection::Inbound,
            PaymentStatus::Succeeded,
        );
        // Append an unknown odd TLV (1_000_999); `write_tlv_fields!` writes the outer length prefix.
        let mut framed = Vec::new();
        let extra: u32 = 42;
        (|| -> Result<(), lightning::io::Error> {
            write_tlv_fields!(&mut framed, {
                (0, details.id, required),
                (2, None::<Option<lightning_types::payment::PaymentPreimage>>, required),
                (3, details.kind, required),
                (4, None::<Option<lightning_types::payment::PaymentSecret>>, required),
                (5, details.latest_update_timestamp, required),
                (6, details.amount_msat, required),
                (7, details.fee_paid_msat, option),
                (8, details.direction, required),
                (10, details.status, required),
                (1_000_999, extra, required)
            });
            Ok(())
        })()
        .unwrap();

        let decoded = DecodedStoredPayment::decode(&framed).unwrap();
        assert!(decoded.is_lightning());
        assert!(decoded.is_qualifying_inbound_bolt11_claim(&hash));
        assert_eq!(decoded.payment_hash(), Some(hash));
    }
}
