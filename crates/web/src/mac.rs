//! Spec 01, The web bridge: a link's id, and the `Tender-Mac` over a nonce, a status and a body.

use std::fmt;

use bitcoin_hashes::{Hash, HashEngine, Hmac, HmacEngine, sha256};
use http::StatusCode;

use crate::admit::Config;
use crate::credential::{Code, LinkId};
use crate::hex;
use sealed::KeyBytes;

/// The bytes a link's id is the SHA-256 of, before the origin, a zero byte and the code.
const LINK_ID_PREFIX: &[u8] = b"tender-web/id\0";

/// A credential that keys an HMAC with its 32 raw bytes, never its hex; sealed, so no caller
/// outside the crate reads them.
pub trait MacKey: sealed::KeyBytes {}

pub(crate) mod sealed {
    pub trait KeyBytes {
        fn key_bytes(&self) -> &[u8; 32];
    }
}

/// A request's `Tender-Nonce`: 16 bytes, 32 lowercase hex digits on the wire.
#[derive(Clone, Copy, Eq, PartialEq)]
pub struct Nonce([u8; 16]);

impl Nonce {
    /// The nonce `text` names, when it is exactly 32 lowercase hex digits.
    pub(crate) fn from_hex(text: &[u8]) -> Option<Self> {
        hex::decode(text).map(Self)
    }
}

impl fmt::Debug for Nonce {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Nonce(<redacted>)")
    }
}

/// A `Tender-Mac`: the HMAC-SHA256 of a response, displayed as 64 lowercase hex digits.
#[derive(Clone, Copy, Debug)]
#[cfg_attr(test, derive(Eq, PartialEq))]
pub struct Mac([u8; 32]);

impl fmt::Display for Mac {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex::encode(&self.0))
    }
}

/// The SHA-256 of `tender-web/id`, a zero byte, the origin, a zero byte and the code's 32
/// bytes: what a page presents for a link.
pub fn link_id(config: &Config, code: &Code) -> LinkId {
    let mut engine = sha256::Hash::engine();
    engine.input(LINK_ID_PREFIX);
    engine.input(config.origin().as_bytes());
    engine.input(&[0]);
    engine.input(code.key_bytes());
    LinkId::new(sha256::Hash::from_engine(engine).to_byte_array())
}

/// The MAC under `key` of the 16 nonce bytes, the status as two bytes big-endian, and the body.
pub fn sign(key: &impl MacKey, nonce: &Nonce, status: StatusCode, body: &[u8]) -> Mac {
    let mut engine = HmacEngine::<sha256::Hash>::new(key.key_bytes());
    engine.input(&nonce.0);
    engine.input(&status.as_u16().to_be_bytes());
    engine.input(body);
    Mac(Hmac::<sha256::Hash>::from_engine(engine).to_byte_array())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Key([u8; 32]);

    impl sealed::KeyBytes for Key {
        fn key_bytes(&self) -> &[u8; 32] {
            &self.0
        }
    }

    impl MacKey for Key {}

    fn bytes<const N: usize>(text: &str) -> [u8; N] {
        hex::decode(text.as_bytes()).unwrap()
    }

    /// The vector the page's own test checks: key 00..1f, nonce a0..af, status 200, the body
    /// `{"id":"07"}`, computed with Python's `hmac` over the same framing.
    const KEY: [u8; 32] = [
        0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e,
        0x0f, 0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b, 0x1c, 0x1d,
        0x1e, 0x1f,
    ];
    const NONCE: [u8; 16] = [
        0xa0, 0xa1, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xab, 0xac, 0xad, 0xae,
        0xaf,
    ];
    const BODY: &[u8] = br#"{"id":"07"}"#;

    #[test]
    fn a_response_is_signed_over_its_nonce_status_and_body_in_that_order() {
        let mac = sign(&Key(KEY), &Nonce(NONCE), StatusCode::OK, BODY);
        assert_eq!(
            mac.to_string(),
            "030e1be7114f7f3f2cc1c835fd5cda65dc69d49fc0d0d66e39019f5845c5028e"
        );
        let mut other_key = KEY;
        other_key[0] ^= 1;
        let mut other_nonce = NONCE;
        other_nonce[15] ^= 1;
        assert_ne!(
            sign(&Key(other_key), &Nonce(NONCE), StatusCode::OK, BODY),
            mac
        );
        assert_ne!(
            sign(&Key(KEY), &Nonce(other_nonce), StatusCode::OK, BODY),
            mac
        );
        assert_ne!(
            sign(&Key(KEY), &Nonce(NONCE), StatusCode::CREATED, BODY),
            mac
        );
        assert_ne!(
            sign(&Key(KEY), &Nonce(NONCE), StatusCode::OK, br#"{"id":"08"}"#),
            mac
        );
    }

    #[test]
    fn a_links_id_is_the_sha256_of_the_prefix_the_origin_and_the_codes_bytes() {
        // Python: hashlib.sha256(b"tender-web/id\0http://127.0.0.1:8080\0" + bytes([0x42] * 32)).
        assert_eq!(
            link_id(
                &Config::new(8080, false, &[]).unwrap(),
                &Code::new([0x42; 32])
            ),
            LinkId::new(bytes::<32>(
                "f1dfa5e09e5c1089be927973f2336d3eb19ef6274020e664431d2ba9b2175e06"
            ))
        );
    }

    #[test]
    fn a_nonce_is_exactly_32_lowercase_hex_digits() {
        assert_eq!(
            Nonce::from_hex(b"a0a1a2a3a4a5a6a7a8a9aaabacadaeaf"),
            Some(Nonce(NONCE))
        );
        assert_eq!(Nonce::from_hex(b"A0A1A2A3A4A5A6A7A8A9AAABACADAEAF"), None);
        assert_eq!(Nonce::from_hex(b"a0a1a2a3a4a5a6a7a8a9aaabacadae"), None);
        assert_eq!(format!("{:?}", Nonce(NONCE)), "Nonce(<redacted>)");
    }
}
