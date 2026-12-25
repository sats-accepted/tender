//! Spec 01, The API: lowercase hexadecimal encoding and strict decoding for cursors and keys.

use std::fmt;

pub(crate) fn fmt_lower(f: &mut fmt::Formatter<'_>, bytes: &[u8]) -> fmt::Result {
    for byte in bytes {
        write!(f, "{byte:02x}")?;
    }
    Ok(())
}

pub(crate) fn lower_nibble(byte: u8, offset: usize) -> Result<u8, (u8, usize)> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        _ => Err((byte, offset)),
    }
}

/// Decodes even-length lowercase hex into `out`; caller validates exact length beforehand.
pub(crate) fn decode_lower_into(hex: &str, out: &mut [u8]) -> Result<(), (u8, usize)> {
    let (pairs, _) = hex.as_bytes().as_chunks::<2>();
    for (index, (slot, &[high, low])) in out.iter_mut().zip(pairs).enumerate() {
        let offset = index * 2;
        let hi = lower_nibble(high, offset)?;
        let lo = lower_nibble(low, offset + 1)?;
        *slot = (hi << 4) | lo;
    }
    Ok(())
}
