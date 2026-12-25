//! Spec 01, The API: opaque cursors for paginated collection reads.

use std::fmt;
use std::str::FromStr;

/// Error decoding an opaque list cursor.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum CursorError {
    #[error("cursor token is empty")]
    EmptyToken,
    #[error("cursor hex contains invalid byte 0x{byte:02x} at offset {offset}")]
    InvalidHex { byte: u8, offset: usize },
    #[error("cursor hex has odd length {len}")]
    OddHexLength { len: usize },
    #[error("cursor {cursor:?} does not start with expected prefix {expected:?}")]
    WrongPrefix {
        cursor: String,
        expected: &'static str,
    },
}

/// Opaque cursor positioning a `GET /invoices` page read.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct InvoiceCursor(Vec<u8>);

impl InvoiceCursor {
    pub const PREFIX: &'static str = "invoices.";

    /// Wraps non-empty raw store page-token bytes.
    ///
    /// # Errors
    ///
    /// Returns [`CursorError::EmptyToken`] when `bytes` is empty.
    pub fn new(bytes: Vec<u8>) -> Result<Self, CursorError> {
        if bytes.is_empty() {
            return Err(CursorError::EmptyToken);
        }
        Ok(Self(bytes))
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Display for InvoiceCursor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(Self::PREFIX)?;
        for byte in &self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

fn lower_nibble(byte: u8, offset: usize) -> Result<u8, CursorError> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        _ => Err(CursorError::InvalidHex { byte, offset }),
    }
}

impl FromStr for InvoiceCursor {
    type Err = CursorError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let hex = s
            .strip_prefix(Self::PREFIX)
            .ok_or_else(|| CursorError::WrongPrefix {
                cursor: s.to_string(),
                expected: Self::PREFIX,
            })?;
        if hex.is_empty() {
            return Err(CursorError::EmptyToken);
        }
        let bytes = hex.as_bytes();
        if !bytes.len().is_multiple_of(2) {
            return Err(CursorError::OddHexLength { len: bytes.len() });
        }
        let (pairs, _) = bytes.as_chunks::<2>();
        let mut out = Vec::with_capacity(pairs.len());
        for (index, &[high, low]) in pairs.iter().enumerate() {
            let offset = index * 2;
            let hi = lower_nibble(high, offset)?;
            let lo = lower_nibble(low, offset + 1)?;
            out.push((hi << 4) | lo);
        }
        Ok(Self(out))
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn new_rejects_empty_bytes() {
        assert_eq!(InvoiceCursor::new(Vec::new()), Err(CursorError::EmptyToken));
        let cursor = InvoiceCursor::new(b"12".to_vec()).unwrap();
        assert_eq!(cursor.as_bytes(), b"12");
        assert_eq!(cursor.to_string(), "invoices.3132");
    }

    #[test]
    fn rejects_wrong_prefix_empty_odd_and_invalid_hex() {
        for bad in ["", "payments.31", "invoice.31", "INVOICES.31", "31"] {
            assert_eq!(
                bad.parse::<InvoiceCursor>(),
                Err(CursorError::WrongPrefix {
                    cursor: bad.to_string(),
                    expected: InvoiceCursor::PREFIX,
                }),
                "{bad}"
            );
        }
        assert_eq!(
            "invoices.".parse::<InvoiceCursor>(),
            Err(CursorError::EmptyToken)
        );
        for (bad, len) in [("invoices.3", 1), ("invoices.313", 3)] {
            assert_eq!(
                bad.parse::<InvoiceCursor>(),
                Err(CursorError::OddHexLength { len }),
                "{bad}"
            );
        }
        for (bad, byte, offset) in [
            ("invoices.3A", b'A', 1),
            ("invoices.AB", b'A', 0),
            ("invoices.zz", b'z', 0),
            ("invoices.31  ", b' ', 2),
        ] {
            assert_eq!(
                bad.parse::<InvoiceCursor>(),
                Err(CursorError::InvalidHex { byte, offset }),
                "{bad}"
            );
        }
    }

    proptest! {
        #[test]
        fn non_empty_bytes_round_trip_through_display_and_from_str(
            bytes in prop::collection::vec(any::<u8>(), 1..=64)
        ) {
            let cursor = InvoiceCursor::new(bytes.clone()).unwrap();
            let text = cursor.to_string();
            let parsed: InvoiceCursor = text.parse().unwrap();
            prop_assert_eq!(parsed.as_bytes(), bytes.as_slice());
            prop_assert_eq!(parsed, cursor);
        }
    }
}
