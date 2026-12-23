//! What `net-pay` is given to pay: the text of spec 01's QR codes and the forms a send takes
//! (Invoices and sends), read only far enough to tell an invoice from an address.

use std::str::FromStr;

/// What a text asks to have paid. The payer node checks an invoice, bitcoind an address.
#[derive(Debug, Eq, PartialEq)]
pub enum Payable {
    Address(String),
    Invoice(String),
}

#[derive(Debug, Eq, PartialEq, thiserror::Error)]
#[error(
    "{0:?} is neither a BOLT11 invoice (bare, behind lightning: or as bitcoin:?lightning=) \
     nor an on-chain address (bare or behind bitcoin:)"
)]
pub struct NotPayable(String);

impl FromStr for Payable {
    type Err = NotPayable;

    fn from_str(text: &str) -> Result<Self, NotPayable> {
        let trimmed = text.trim();
        let read = if let Some(rest) = strip_scheme(trimmed, "lightning:") {
            invoice(rest)
        } else if let Some(rest) = strip_scheme(trimmed, "bitcoin:") {
            let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
            // An invoice beside an address is the one paid.
            query
                .split('&')
                .filter_map(|pair| pair.split_once('='))
                .find(|(key, _)| key.eq_ignore_ascii_case("lightning"))
                .map_or_else(|| address(path), |(_, value)| invoice(value))
        } else {
            invoice(trimmed).or_else(|| address(trimmed))
        };
        read.ok_or_else(|| NotPayable(text.to_string()))
    }
}

fn strip_scheme<'a>(text: &'a str, scheme: &str) -> Option<&'a str> {
    text.split_at_checked(scheme.len())
        .filter(|(head, _)| head.eq_ignore_ascii_case(scheme))
        .map(|(_, rest)| rest)
}

/// A mainnet, testnet, signet or regtest invoice by its prefix, lowercased if all uppercase.
fn invoice(text: &str) -> Option<Payable> {
    let prefixed = ["lnbc", "lntb"]
        .iter()
        .any(|prefix| strip_scheme(text, prefix).is_some());
    (prefixed && text.chars().all(|c| c.is_ascii_alphanumeric())).then(|| {
        let mixed = text.chars().any(|c| c.is_ascii_lowercase());
        Payable::Invoice(if mixed {
            text.to_string()
        } else {
            text.to_ascii_lowercase()
        })
    })
}

/// As given, since base58's case is part of the address. No address starts with `ln`, and none
/// is shorter than 26 characters.
fn address(text: &str) -> Option<Payable> {
    (text.len() >= 26
        && strip_scheme(text, "ln").is_none()
        && text.chars().all(|c| c.is_ascii_alphanumeric()))
    .then(|| Payable::Address(text.to_string()))
}

#[cfg(test)]
mod tests {
    use super::{NotPayable, Payable};

    const INVOICE: &str = "lnbcrt500u1pexample0qqqsyq";
    const SEGWIT: &str = "bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080";
    const BASE58: &str = "mipcBbFg9gMiCh81Kj8tqqdgoZub1ZJRfn";

    #[test]
    fn reads_an_invoice_in_every_form_and_case() {
        let upper = INVOICE.to_ascii_uppercase();
        for text in [
            INVOICE.to_string(),
            upper.clone(),
            format!("lightning:{INVOICE}"),
            format!("LIGHTNING:{upper}"),
            format!("bitcoin:?lightning={upper}"),
            format!("BITCOIN:?LIGHTNING={upper}"),
            format!("bitcoin:{SEGWIT}?amount=0.001&lightning={INVOICE}"),
        ] {
            assert_eq!(
                text.parse(),
                Ok(Payable::Invoice(INVOICE.to_string())),
                "{text}"
            );
        }
    }

    #[test]
    fn reads_an_address_and_keeps_its_case() {
        let upper = SEGWIT.to_ascii_uppercase();
        for (text, address) in [
            (SEGWIT.to_string(), SEGWIT),
            (format!("bitcoin:{upper}"), upper.as_str()),
            (BASE58.to_string(), BASE58),
            (format!("BITCOIN:{BASE58}?amount=0.001"), BASE58),
        ] {
            assert_eq!(
                text.parse(),
                Ok(Payable::Address(address.to_string())),
                "{text}"
            );
        }
    }

    #[test]
    fn refuses_what_is_neither() {
        for text in [
            "",
            "hello",
            "bitcoin:",
            "bitcoin:?amount=1",
            "bitcoin:?lightning=",
            "lightning:",
            &format!("lightning:{SEGWIT}"),
            "lnurl1dp68gurn8ghj7um9wfmxjcm99e3k7mf0",
        ] {
            assert_eq!(
                text.parse::<Payable>(),
                Err(NotPayable(text.to_string())),
                "{text}"
            );
        }
    }
}
