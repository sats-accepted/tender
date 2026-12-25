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
        fmt_cursor(f, Self::PREFIX, &self.0)
    }
}

/// Opaque cursor positioning a `GET /activity` page read.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ActivityCursor(Vec<u8>);

impl ActivityCursor {
    pub const PREFIX: &'static str = "activity.";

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

impl fmt::Display for ActivityCursor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt_cursor(f, Self::PREFIX, &self.0)
    }
}

fn fmt_cursor(f: &mut fmt::Formatter<'_>, prefix: &'static str, bytes: &[u8]) -> fmt::Result {
    f.write_str(prefix)?;
    crate::hex::fmt_lower(f, bytes)
}

fn parse_cursor(s: &str, prefix: &'static str) -> Result<Vec<u8>, CursorError> {
    let hex = s
        .strip_prefix(prefix)
        .ok_or_else(|| CursorError::WrongPrefix {
            cursor: s.to_string(),
            expected: prefix,
        })?;
    if hex.is_empty() {
        return Err(CursorError::EmptyToken);
    }
    let bytes = hex.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return Err(CursorError::OddHexLength { len: bytes.len() });
    }
    let mut out = vec![0_u8; bytes.len() / 2];
    crate::hex::decode_lower_into(hex, &mut out)
        .map_err(|(byte, offset)| CursorError::InvalidHex { byte, offset })?;
    Ok(out)
}

impl FromStr for InvoiceCursor {
    type Err = CursorError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        parse_cursor(s, Self::PREFIX).map(Self)
    }
}

impl FromStr for ActivityCursor {
    type Err = CursorError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        parse_cursor(s, Self::PREFIX).map(Self)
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

    #[test]
    fn activity_cursor_new_and_rejects_malformed_inputs() {
        assert_eq!(
            ActivityCursor::new(Vec::new()),
            Err(CursorError::EmptyToken)
        );
        let cursor = ActivityCursor::new(b"ab".to_vec()).unwrap();
        assert_eq!(cursor.as_bytes(), b"ab");
        assert_eq!(cursor.to_string(), "activity.6162");

        for bad in ["", "invoices.31", "act.31", "ACTIVITY.31", "31"] {
            assert_eq!(
                bad.parse::<ActivityCursor>(),
                Err(CursorError::WrongPrefix {
                    cursor: bad.to_string(),
                    expected: ActivityCursor::PREFIX,
                }),
                "{bad}"
            );
        }
        assert_eq!(
            "activity.".parse::<ActivityCursor>(),
            Err(CursorError::EmptyToken)
        );
        for (bad, len) in [("activity.3", 1), ("activity.313", 3)] {
            assert_eq!(
                bad.parse::<ActivityCursor>(),
                Err(CursorError::OddHexLength { len }),
                "{bad}"
            );
        }
        for (bad, byte, offset) in [
            ("activity.3A", b'A', 1),
            ("activity.AA", b'A', 0),
            ("activity.zz", b'z', 0),
            ("activity.31  ", b' ', 2),
        ] {
            assert_eq!(
                bad.parse::<ActivityCursor>(),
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

        #[test]
        fn activity_cursor_round_trips_non_empty_bytes(
            bytes in prop::collection::vec(any::<u8>(), 1..=64)
        ) {
            let cursor = ActivityCursor::new(bytes.clone()).unwrap();
            let text = cursor.to_string();
            let parsed: ActivityCursor = text.parse().unwrap();
            prop_assert_eq!(parsed.as_bytes(), bytes.as_slice());
            prop_assert_eq!(parsed, cursor);
        }
    }
}
