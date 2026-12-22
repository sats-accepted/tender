//! Spec 01, The web bridge: credentials, nonces and hashes on the wire are lowercase hex.

/// `text` as `N` bytes, when it is exactly `2 * N` lowercase hex digits.
pub(crate) fn decode<const N: usize>(text: &[u8]) -> Option<[u8; N]> {
    if text.len() != N.checked_mul(2)? {
        return None;
    }
    let nibbles = text
        .iter()
        .map(|&digit| nibble(digit))
        .collect::<Option<Vec<u8>>>()?;
    let (pairs, _) = nibbles.as_chunks::<2>();
    pairs
        .iter()
        .map(|[high, low]| high << 4 | low)
        .collect::<Vec<u8>>()
        .try_into()
        .ok()
}

pub(crate) fn encode(bytes: &[u8]) -> String {
    bytes
        .iter()
        .flat_map(|byte| [byte >> 4, byte & 0x0f])
        .filter_map(|nibble| char::from_digit(u32::from(nibble), 16))
        .collect()
}

fn nibble(digit: u8) -> Option<u8> {
    match digit {
        b'0'..=b'9' => Some(digit - b'0'),
        b'a'..=b'f' => Some(digit - b'a' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn only_exactly_two_lowercase_digits_a_byte_decode() {
        assert_eq!(decode::<2>(b"00ff"), Some([0x00, 0xff]));
        assert_eq!(decode::<2>(b"00FF"), None);
        assert_eq!(decode::<2>(b"00f"), None);
        assert_eq!(decode::<2>(b"00ff0"), None);
        assert_eq!(decode::<2>(b"00fg"), None);
        assert_eq!(decode::<2>(b"%0ff"), None);
    }

    proptest! {
        #[test]
        fn encoded_bytes_decode_to_themselves(bytes in any::<[u8; 32]>()) {
            prop_assert_eq!(decode::<32>(encode(&bytes).as_bytes()), Some(bytes));
        }
    }
}
