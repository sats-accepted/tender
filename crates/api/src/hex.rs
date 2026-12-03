//! Spec 01, The API: a payment hash, in a path or a record's name, as lowercase hex.

/// The 32 bytes `hex` spells in lowercase hex; `None` for any other text.
pub fn bytes32(hex: &str) -> Option<[u8; 32]> {
    let digit = |byte: u8| match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    };
    let bytes: Vec<u8> = hex
        .as_bytes()
        .chunks(2)
        .map(|pair| match pair {
            [high, low] => Some(digit(*high)? << 4 | digit(*low)?),
            _ => None,
        })
        .collect::<Option<_>>()?;
    bytes.try_into().ok()
}

#[cfg(test)]
mod tests {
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
}
