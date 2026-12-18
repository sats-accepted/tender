//! Spec 01, The API: a payment hash, in a path or a record's name, as lowercase hex.

/// The 32 bytes `hex` spells in lowercase hex; `None` for any other text.
pub fn bytes32(hex: &str) -> Option<[u8; 32]> {
    let digit = |byte: u8| match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    };
    let bytes: &[u8; 64] = hex.as_bytes().try_into().ok()?;
    let (pairs, _) = bytes.as_chunks::<2>();
    let mut out = [0_u8; 32];
    out.iter_mut()
        .zip(pairs)
        .try_for_each(|(slot, &[high, low])| {
            *slot = digit(high)? << 4 | digit(low)?;
            Some(())
        })?;
    Some(out)
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use proptest::prelude::*;

    use super::*;

    #[test]
    fn thirty_two_bytes_read_from_lowercase_hex_only() {
        assert_eq!(bytes32(&"07".repeat(32)), Some([7; 32]));
        for refused in [
            "07",
            &"0G".repeat(32),
            &"AB".repeat(32),
            &"07".repeat(33),
            "0",
        ] {
            assert_eq!(bytes32(refused), None, "{refused}");
        }
    }

    fn lowercase(bytes: [u8; 32]) -> String {
        bytes.iter().fold(String::new(), |mut hex, byte| {
            write!(hex, "{byte:02x}").unwrap();
            hex
        })
    }

    proptest! {
        #[test]
        fn thirty_two_bytes_round_trip_through_lowercase_hex(bytes: [u8; 32]) {
            prop_assert_eq!(bytes32(&lowercase(bytes)), Some(bytes));
        }

        #[test]
        fn only_the_lowercase_hex_of_32_bytes_reads(
            text in "[0-9a-f]{62,66}|[0-9a-fA-F]{62,66}|.{0,70}",
        ) {
            if let Some(bytes) = bytes32(&text) {
                prop_assert_eq!(text, lowercase(bytes));
            }
        }
    }
}
