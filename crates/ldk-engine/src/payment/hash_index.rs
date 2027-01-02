// This file is Copyright its original authors, visible in version control history.
//
// This file is licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. You may not use this file except in
// accordance with one or both of these licenses.

use std::fmt;

use lightning::ln::channelmanager::PaymentId;

use crate::payment::PaymentRecord;

/// Binary format version for `tender / payment_hashes / <payment_hash_hex>` records.
pub const PAYMENT_HASH_INDEX_RECORD_VERSION: u8 = 1;

/// Bidirectional `payment_hash -> (inbound, outbound)` index entry stored under
/// `tender / payment_hashes / <payment_hash_hex>`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PaymentHashEntry {
    /// Inbound BOLT 11 payment ID (either a pre-claim barrier or a settled claim).
    pub inbound: Option<PaymentId>,
    /// Outbound Lightning payment ID indexed under this payment hash.
    pub outbound: Option<PaymentId>,
}

/// Errors returned when decoding a v1 [`PaymentHashEntry`] fails strict validation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaymentHashEntryDecodeError {
    /// Both `inbound` and `outbound` were `None`; empty entries are never persisted.
    EmptyEntry,
    /// Input buffer was empty.
    EmptyPayload,
    /// Option tag byte was outside `{0, 1}`.
    InvalidOptionTag {
        /// Field name carrying the invalid tag.
        field: &'static str,
        /// Invalid tag byte observed.
        tag: u8,
    },
    /// Input contained unexpected trailing bytes after the `outbound` field.
    TrailingBytes(usize),
    /// Input ended before a full field could be read.
    Truncated {
        /// Field name that ran out of bytes.
        field: &'static str,
    },
    /// Leading format version byte was not [`PAYMENT_HASH_INDEX_RECORD_VERSION`].
    UnsupportedVersion(u8),
}

impl fmt::Display for PaymentHashEntryDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyEntry => write!(f, "payment hash entry has neither inbound nor outbound id"),
            Self::EmptyPayload => write!(f, "payment hash entry payload is empty"),
            Self::InvalidOptionTag { field, tag } => {
                write!(f, "invalid option tag {tag} for payment hash entry {field}")
            }
            Self::TrailingBytes(n) => write!(f, "payment hash entry has {n} trailing bytes"),
            Self::Truncated { field } => {
                write!(f, "payment hash entry truncated while reading {field}")
            }
            Self::UnsupportedVersion(v) => {
                write!(f, "unsupported payment hash entry version {v}")
            }
        }
    }
}

impl std::error::Error for PaymentHashEntryDecodeError {}

impl PaymentHashEntry {
    /// Returns `true` when neither `inbound` nor `outbound` is populated.
    pub fn is_empty(&self) -> bool {
        self.inbound.is_none() && self.outbound.is_none()
    }

    /// Encodes a non-empty entry into v1 binary format (35 or 67 bytes).
    ///
    /// Returns `None` if both `inbound` and `outbound` are `None` so callers remove the key
    /// instead of persisting an empty entry.
    pub fn encode(&self) -> Option<Vec<u8>> {
        if self.is_empty() {
            return None;
        }
        let len = 3
            + usize::from(self.inbound.is_some()) * 32
            + usize::from(self.outbound.is_some()) * 32;
        let mut out = Vec::with_capacity(len);
        out.push(PAYMENT_HASH_INDEX_RECORD_VERSION);
        encode_opt_id(&mut out, self.inbound);
        encode_opt_id(&mut out, self.outbound);
        Some(out)
    }

    /// Decodes a v1 binary entry, rejecting empty payloads, unknown versions, invalid option tags,
    /// truncated payloads, trailing bytes, and all-`None` entries.
    pub fn decode(bytes: &[u8]) -> Result<Self, PaymentHashEntryDecodeError> {
        let (&version, rest) = bytes
            .split_first()
            .ok_or(PaymentHashEntryDecodeError::EmptyPayload)?;
        if version != PAYMENT_HASH_INDEX_RECORD_VERSION {
            return Err(PaymentHashEntryDecodeError::UnsupportedVersion(version));
        }
        let (inbound, rest) = decode_opt_id(rest, "inbound")?;
        let (outbound, rest) = decode_opt_id(rest, "outbound")?;
        if !rest.is_empty() {
            return Err(PaymentHashEntryDecodeError::TrailingBytes(rest.len()));
        }
        let entry = Self { inbound, outbound };
        if entry.is_empty() {
            return Err(PaymentHashEntryDecodeError::EmptyEntry);
        }
        Ok(entry)
    }
}

fn encode_opt_id(out: &mut Vec<u8>, id: Option<PaymentId>) {
    match id {
        None => out.push(0),
        Some(id) => {
            out.push(1);
            out.extend_from_slice(&id.0);
        }
    }
}

fn decode_opt_id<'a>(
    bytes: &'a [u8],
    field: &'static str,
) -> Result<(Option<PaymentId>, &'a [u8]), PaymentHashEntryDecodeError> {
    let (&tag, rest) = bytes
        .split_first()
        .ok_or(PaymentHashEntryDecodeError::Truncated { field })?;
    match tag {
        0 => Ok((None, rest)),
        1 => {
            if rest.len() < 32 {
                return Err(PaymentHashEntryDecodeError::Truncated { field });
            }
            let (raw, tail) = rest.split_at(32);
            let mut id = [0u8; 32];
            id.copy_from_slice(raw);
            Ok((Some(PaymentId(id)), tail))
        }
        other => Err(PaymentHashEntryDecodeError::InvalidOptionTag { field, tag: other }),
    }
}

/// Result of looking up Lightning payment state for a single payment hash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaymentHashLookup {
    /// Whether an inbound payment record (or active inbound claim) exists for this hash.
    pub has_inbound: bool,
    /// The outbound Lightning payment record indexed under this hash, if any.
    pub outbound: Option<PaymentRecord>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payment_hash_entry_v1_round_trips_exact_sizes() {
        let in_id = PaymentId([0x11; 32]);
        let out_id = PaymentId([0x22; 32]);

        let inbound_only = PaymentHashEntry {
            inbound: Some(in_id),
            outbound: None,
        };
        let encoded_in = inbound_only.encode().expect("non-empty");
        assert_eq!(encoded_in.len(), 35);
        assert_eq!(encoded_in[0], PAYMENT_HASH_INDEX_RECORD_VERSION);
        assert_eq!(PaymentHashEntry::decode(&encoded_in), Ok(inbound_only));

        let outbound_only = PaymentHashEntry {
            inbound: None,
            outbound: Some(out_id),
        };
        let encoded_out = outbound_only.encode().expect("non-empty");
        assert_eq!(encoded_out.len(), 35);
        assert_eq!(PaymentHashEntry::decode(&encoded_out), Ok(outbound_only));

        let both = PaymentHashEntry {
            inbound: Some(in_id),
            outbound: Some(out_id),
        };
        let encoded_both = both.encode().expect("non-empty");
        assert_eq!(encoded_both.len(), 67);
        assert_eq!(PaymentHashEntry::decode(&encoded_both), Ok(both));

        let empty = PaymentHashEntry::default();
        assert!(empty.is_empty());
        assert_eq!(empty.encode(), None);
    }

    #[test]
    fn payment_hash_entry_v1_rejects_corrupt_inputs() {
        assert_eq!(
            PaymentHashEntry::decode(&[]),
            Err(PaymentHashEntryDecodeError::EmptyPayload)
        );
        assert_eq!(
            PaymentHashEntry::decode(&[0, 0, 0]),
            Err(PaymentHashEntryDecodeError::UnsupportedVersion(0))
        );
        assert_eq!(
            PaymentHashEntry::decode(&[2, 0, 0]),
            Err(PaymentHashEntryDecodeError::UnsupportedVersion(2))
        );
        assert_eq!(
            PaymentHashEntry::decode(&[1, 0, 0]),
            Err(PaymentHashEntryDecodeError::EmptyEntry)
        );
        assert_eq!(
            PaymentHashEntry::decode(&[1, 2, 0]),
            Err(PaymentHashEntryDecodeError::InvalidOptionTag {
                field: "inbound",
                tag: 2,
            })
        );
        assert_eq!(
            PaymentHashEntry::decode(&[1, 0, 3]),
            Err(PaymentHashEntryDecodeError::InvalidOptionTag {
                field: "outbound",
                tag: 3,
            })
        );
        assert_eq!(
            PaymentHashEntry::decode(&[1]),
            Err(PaymentHashEntryDecodeError::Truncated { field: "inbound" })
        );
        let mut trunc_in = vec![1, 1];
        trunc_in.extend_from_slice(&[0xaa; 31]);
        assert_eq!(
            PaymentHashEntry::decode(&trunc_in),
            Err(PaymentHashEntryDecodeError::Truncated { field: "inbound" })
        );
        assert_eq!(
            PaymentHashEntry::decode(&[1, 0]),
            Err(PaymentHashEntryDecodeError::Truncated { field: "outbound" })
        );
        let mut trunc_out = vec![1, 0, 1];
        trunc_out.extend_from_slice(&[0xbb; 31]);
        assert_eq!(
            PaymentHashEntry::decode(&trunc_out),
            Err(PaymentHashEntryDecodeError::Truncated { field: "outbound" })
        );

        let mut trailing = PaymentHashEntry {
            inbound: Some(PaymentId([0x33; 32])),
            outbound: None,
        }
        .encode()
        .unwrap();
        trailing.push(0);
        assert_eq!(
            PaymentHashEntry::decode(&trailing),
            Err(PaymentHashEntryDecodeError::TrailingBytes(1))
        );
    }
}
