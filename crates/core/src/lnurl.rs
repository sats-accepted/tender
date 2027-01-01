//! Spec 01, Invoices and sends: the Lightning Address and LNURL-pay targets a payer names, what a service's answers
//! must hold, and the invoice its callback returns.

use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use bitcoin::bech32::primitives::decode::{CheckedHrpstring, CheckedHrpstringError};
use bitcoin::bech32::{Bech32, Checksum};
use bitcoin::hashes::{Hash as _, sha256};
use lightning_invoice::{Bolt11Invoice, Bolt11InvoiceDescriptionRef, ParseOrSemanticError};

use crate::amount::Msat;
use crate::network::Network;
use crate::scan::{InvoiceCurrency, Payable, ScanError, scan};

/// Why a URL is not one the wallet requests.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum UrlError {
    #[error("it holds a space, a control character, a backslash or a character outside ASCII")]
    Character,
    #[error("it is cleartext http, taken only to a loopback host on regtest")]
    Cleartext,
    #[error("it holds credentials")]
    Credentials,
    #[error("it has a fragment")]
    Fragment,
    #[error("its host is not a name or an IPv4 address")]
    Host,
    #[error("its host is an onion service, which the wallet cannot reach")]
    Onion,
    #[error("its port is not a number from 1 to 65535")]
    Port,
    #[error("it is neither http nor https")]
    Scheme,
}

/// Whether a `host[:port]` names loopback, once it is a valid one.
fn authority(authority: &str) -> Result<bool, UrlError> {
    if authority.contains('@') {
        return Err(UrlError::Credentials);
    }
    let (host, port) = authority
        .split_once(':')
        .map_or((authority, None), |(host, port)| (host, Some(port)));
    let label = |label: &str| {
        !label.is_empty()
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    };
    if !host.split('.').all(label) {
        return Err(UrlError::Host);
    }
    if host
        .rsplit('.')
        .next()
        .is_some_and(|top| top.eq_ignore_ascii_case("onion"))
    {
        return Err(UrlError::Onion);
    }
    let numeric = |port: &str| {
        port.bytes().all(|byte| byte.is_ascii_digit()) && port.parse::<u16>().is_ok_and(|p| p != 0)
    };
    if !port.is_none_or(numeric) {
        return Err(UrlError::Port);
    }
    Ok(host == "127.0.0.1" || host.eq_ignore_ascii_case("localhost"))
}

/// An `https` URL, or an `http` one to loopback, with no credentials or fragment.
#[derive(Clone, Debug, Eq, PartialEq)]
struct HttpUrl {
    text: String,
    cleartext: bool,
}

impl HttpUrl {
    fn parse(text: &str) -> Result<Self, UrlError> {
        // An HTTP client may read `\` as `/`, which would move where the host ends.
        if !text
            .bytes()
            .all(|byte| byte.is_ascii_graphic() && byte != b'\\')
        {
            return Err(UrlError::Character);
        }
        if text.contains('#') {
            return Err(UrlError::Fragment);
        }
        let (scheme, rest) = text.split_once("://").ok_or(UrlError::Scheme)?;
        let cleartext = match scheme {
            scheme if scheme.eq_ignore_ascii_case("http") => true,
            scheme if scheme.eq_ignore_ascii_case("https") => false,
            _ => return Err(UrlError::Scheme),
        };
        let host_port = rest.split(['/', '?']).next().unwrap_or(rest);
        let loopback = authority(host_port)?;
        if cleartext && !loopback {
            return Err(UrlError::Cleartext);
        }
        Ok(Self {
            text: text.to_string(),
            cleartext,
        })
    }

    fn on(&self, network: Network) -> Result<&str, UrlError> {
        if self.cleartext && network != Network::Regtest {
            return Err(UrlError::Cleartext);
        }
        Ok(&self.text)
    }
}

/// Why text names no Lightning Address and no LNURL-pay URL.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum LnurlTargetError {
    #[error("BIP 353 names, written with a bitcoin sign, are not supported yet")]
    Bip353Unsupported,
    #[error("the address's domain is refused")]
    Domain(#[source] UrlError),
    #[error("not a valid bech32 LNURL")]
    Encoding(#[source] CheckedHrpstringError),
    #[error("neither a Lightning Address nor an LNURL")]
    NotATarget,
    #[error("the LNURL does not decode to UTF-8")]
    NotUtf8,
    #[error("the LNURL's URL is refused")]
    Url(#[source] UrlError),
    #[error("the address's name holds a character other than a-z, 0-9, -, _, . and +")]
    Username,
}

/// A LUD-16 internet identifier, `name@domain`, lowercase.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LightningAddress {
    user: String,
    domain: String,
    loopback: bool,
}

impl LightningAddress {
    /// The URL its `payRequest` is read from: `https`, or `http` to loopback on regtest.
    pub fn request_url(&self, network: Network) -> String {
        let scheme = match network {
            Network::Regtest if self.loopback => "http",
            Network::Regtest | Network::Signet => "https",
        };
        format!(
            "{scheme}://{}/.well-known/lnurlp/{}",
            self.domain, self.user
        )
    }
}

impl FromStr for LightningAddress {
    type Err = LnurlTargetError;

    /// Takes any ASCII case, as a phone keyboard capitalises, and `@domain` for `_@domain`.
    fn from_str(text: &str) -> Result<Self, LnurlTargetError> {
        if text.starts_with('\u{20bf}') && text.contains('@') {
            return Err(LnurlTargetError::Bip353Unsupported);
        }
        let (user, domain) = text.split_once('@').ok_or(LnurlTargetError::NotATarget)?;
        let user = match user {
            "" => "_".to_string(),
            user => user.to_ascii_lowercase(),
        };
        // `.` and `..` would be read as path segments of the request URL.
        if matches!(user.as_str(), "." | "..")
            || !user.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"-_.+".contains(&byte)
            })
        {
            return Err(LnurlTargetError::Username);
        }
        let domain = domain.to_ascii_lowercase();
        let loopback = authority(&domain).map_err(LnurlTargetError::Domain)?;
        Ok(Self {
            user,
            domain,
            loopback,
        })
    }
}

impl fmt::Display for LightningAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}@{}", self.user, self.domain)
    }
}

/// BIP 173's bech32 without its 90-character cap, as LUD-01 encodes URLs of any length.
enum Lud01 {}

impl Checksum for Lud01 {
    type MidstateRepr = <Bech32 as Checksum>::MidstateRepr;
    // LUD-01, Decoding examples: decodes with a limit of 2000.
    const CODE_LENGTH: usize = 2_000;
    const CHECKSUM_LENGTH: usize = Bech32::CHECKSUM_LENGTH;
    const GENERATOR_SH: [Self::MidstateRepr; 5] = Bech32::GENERATOR_SH;
    const TARGET_RESIDUE: Self::MidstateRepr = Bech32::TARGET_RESIDUE;
}

/// A LUD-01 `lnurl1...` string and the URL it encodes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LnurlPayUrl {
    encoded: String,
    url: HttpUrl,
}

impl LnurlPayUrl {
    /// The URL its `payRequest` is read from.
    ///
    /// # Errors
    ///
    /// It is cleartext and `network` is not regtest.
    pub fn request_url(&self, network: Network) -> Result<&str, UrlError> {
        self.url.on(network)
    }
}

impl FromStr for LnurlPayUrl {
    type Err = LnurlTargetError;

    fn from_str(text: &str) -> Result<Self, LnurlTargetError> {
        let checked = CheckedHrpstring::new::<Lud01>(text).map_err(LnurlTargetError::Encoding)?;
        if !checked.hrp().as_str().eq_ignore_ascii_case("lnurl") {
            return Err(LnurlTargetError::NotATarget);
        }
        let bytes: Vec<u8> = checked.byte_iter().collect();
        let url = String::from_utf8(bytes).map_err(|_| LnurlTargetError::NotUtf8)?;
        Ok(Self {
            encoded: text.to_ascii_lowercase(),
            url: HttpUrl::parse(&url).map_err(LnurlTargetError::Url)?,
        })
    }
}

impl fmt::Display for LnurlPayUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.encoded)
    }
}

/// A reusable payment target, which an LNURL-pay service turns into a fresh invoice.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LnurlTarget {
    Address(LightningAddress),
    Url(LnurlPayUrl),
}

impl LnurlTarget {
    /// The URL its `payRequest` is read from.
    ///
    /// # Errors
    ///
    /// An LNURL's URL is cleartext and `network` is not regtest.
    pub fn request_url(&self, network: Network) -> Result<String, UrlError> {
        match self {
            Self::Address(address) => Ok(address.request_url(network)),
            Self::Url(url) => url.request_url(network).map(str::to_string),
        }
    }
}

impl FromStr for LnurlTarget {
    type Err = LnurlTargetError;

    /// Takes an address or an `lnurl1...`, bare or behind `lightning:` in any case.
    fn from_str(text: &str) -> Result<Self, LnurlTargetError> {
        const SCHEME: &str = "lightning:";
        let bare = text
            .split_at_checked(SCHEME.len())
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case(SCHEME))
            .map_or(text, |(_, rest)| rest);
        let encoded = bare
            .get(..6)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("lnurl1"));
        if encoded && !bare.contains('@') {
            bare.parse().map(Self::Url)
        } else {
            bare.parse().map(Self::Address)
        }
    }
}

impl fmt::Display for LnurlTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Address(address) => address.fmt(f),
            Self::Url(url) => url.fmt(f),
        }
    }
}

/// Parses `text` (surrounding whitespace trimmed) as an [`LnurlTarget`] whose request URL is valid
/// on `network`.
///
/// # Errors
///
/// `text` is not a Lightning Address or bech32 LNURL, or its request URL is refused on `network`.
pub fn parse_lnurl_target(text: &str, network: Network) -> Result<LnurlTarget, LnurlTargetError> {
    let target: LnurlTarget = text.trim().parse()?;
    target.request_url(network).map_err(LnurlTargetError::Url)?;
    Ok(target)
}

/// The URL a `payRequest` has the wallet ask for an invoice.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CallbackUrl(HttpUrl);

impl CallbackUrl {
    /// # Errors
    ///
    /// `url` is not one the wallet requests on `network`.
    pub fn new(url: &str, network: Network) -> Result<Self, UrlError> {
        let url = HttpUrl::parse(url)?;
        url.on(network)?;
        Ok(Self(url))
    }

    /// The callback asking for an invoice of `amount`.
    pub fn build_callback_url(&self, amount: Msat) -> String {
        let url = &self.0.text;
        let separator = match url {
            url if url.ends_with(['?', '&']) => "",
            url if url.contains('?') => "&",
            _ => "?",
        };
        format!("{url}{separator}amount={}", amount.0)
    }
}

/// A service's first answer, parsed from its JSON and not yet checked.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PayRequest<'a> {
    pub tag: &'a str,
    pub callback: &'a str,
    pub min_sendable: Msat,
    pub max_sendable: Msat,
    /// The `metadata` string exactly as the service sent it, which the invoice may commit to.
    pub metadata: &'a str,
    /// The metadata's `text/plain` entry.
    pub description: Option<String>,
    /// Whether any LUD-18 `payerData` field is marked mandatory.
    pub mandatory_payer_data: bool,
}

/// Why a service's first answer is refused.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum LnurlParamsError {
    #[error("the callback URL is refused")]
    Callback(#[source] UrlError),
    #[error("the service requires the payer's identity, which the wallet does not send")]
    MandatoryPayerData,
    #[error("the metadata has no text/plain description")]
    NoDescription,
    #[error("the sendable range from {min} to {max} is empty or starts at zero")]
    Sendable { min: Msat, max: Msat },
    #[error("the answer's tag is {0:?}, not \"payRequest\"")]
    Tag(String),
}

/// An amount a service does not take.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("{amount} is outside the {min} to {max} the service takes")]
pub struct OutsideSendable {
    pub amount: Msat,
    pub min: Msat,
    pub max: Msat,
}

/// A checked LUD-06 `payRequest`: the range is non-empty and above zero.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LnurlPayParams {
    callback: CallbackUrl,
    min_sendable: Msat,
    max_sendable: Msat,
    description: String,
    metadata_hash: [u8; 32],
}

impl LnurlPayParams {
    /// # Errors
    ///
    /// The answer is not a `payRequest` the wallet can pay on `network`.
    pub fn new(request: PayRequest<'_>, network: Network) -> Result<Self, LnurlParamsError> {
        if request.tag != "payRequest" {
            return Err(LnurlParamsError::Tag(request.tag.to_string()));
        }
        let (min, max) = (request.min_sendable, request.max_sendable);
        if min == Msat(0) || min > max {
            return Err(LnurlParamsError::Sendable { min, max });
        }
        if request.mandatory_payer_data {
            return Err(LnurlParamsError::MandatoryPayerData);
        }
        let description = request
            .description
            .filter(|description| !description.is_empty())
            .ok_or(LnurlParamsError::NoDescription)?;
        Ok(Self {
            callback: CallbackUrl::new(request.callback, network)
                .map_err(LnurlParamsError::Callback)?,
            min_sendable: min,
            max_sendable: max,
            description,
            metadata_hash: sha256::Hash::hash(request.metadata.as_bytes()).to_byte_array(),
        })
    }

    /// The callback asking for an invoice of `amount`.
    ///
    /// # Errors
    ///
    /// `amount` is under `minSendable` or over `maxSendable`.
    pub fn callback_url(&self, amount: Msat) -> Result<String, OutsideSendable> {
        let (min, max) = (self.min_sendable, self.max_sendable);
        if amount < min || amount > max {
            return Err(OutsideSendable { amount, min, max });
        }
        Ok(self.callback.build_callback_url(amount))
    }

    pub fn callback(&self) -> &CallbackUrl {
        &self.callback
    }

    pub fn min_sendable(&self) -> Msat {
        self.min_sendable
    }

    pub fn max_sendable(&self) -> Msat {
        self.max_sendable
    }

    /// The smallest whole-satoshi amount inside `[min_sendable, max_sendable]`, if one exists.
    pub fn probe_amount(&self) -> Option<Msat> {
        self.min_sendable
            .0
            .checked_next_multiple_of(1_000)
            .filter(|&probe| probe <= self.max_sendable.0)
            .map(Msat)
    }

    pub fn description(&self) -> &str {
        &self.description
    }

    /// SHA-256 of the raw `metadata` string.
    pub fn metadata_hash(&self) -> [u8; 32] {
        self.metadata_hash
    }
}

/// Why the invoice a callback returned is not paid.
#[derive(Debug, thiserror::Error)]
#[cfg_attr(test, derive(PartialEq))]
pub enum LnurlVerifyError {
    #[error(
        "asked for an invoice of {expected}, got one {}",
        .got.map_or_else(|| "naming none".to_string(), |got| format!("of {got}"))
    )]
    Amount { expected: Msat, got: Option<Msat> },
    #[error("the invoice commits to another description than the service's metadata")]
    DescriptionHash { expected: [u8; 32], got: [u8; 32] },
    #[error(
        "the invoice expired {} s after the Unix epoch, before {} s",
        .expires_at.as_secs(),
        .now.as_secs()
    )]
    Expired { expires_at: Duration, now: Duration },
    #[error("the answer is not a bare BOLT 11 invoice")]
    Invoice(#[source] ParseOrSemanticError),
    #[error("the invoice's currency is {got}, not the wallet's {expected}")]
    Network {
        expected: InvoiceCurrency,
        got: InvoiceCurrency,
    },
    #[error("the invoice is not one the wallet can pay")]
    Unpayable(#[source] ScanError),
}

/// The invoice `pr` of a callback's answer, if it asks `expected_amount` of `network`, has not
/// expired at `now` (since the Unix epoch) and, where it commits to a description by hash,
/// commits to `expected_metadata_hash`. LUD-06's pay flow asks no check of a missing one.
///
/// # Errors
///
/// Any of those does not hold, or `pr` is anything but a bare invoice.
pub fn verify_callback_invoice(
    pr: &str,
    expected_amount: Msat,
    expected_metadata_hash: [u8; 32],
    network: Network,
    now: Duration,
) -> Result<Payable, LnurlVerifyError> {
    let invoice = Bolt11Invoice::from_str(pr).map_err(LnurlVerifyError::Invoice)?;
    let (expected, got) = (
        InvoiceCurrency::from(network),
        InvoiceCurrency::from(invoice.currency()),
    );
    if expected != got {
        return Err(LnurlVerifyError::Network { expected, got });
    }
    if let Some(expires_at) = invoice.expires_at().filter(|&at| at < now) {
        return Err(LnurlVerifyError::Expired { expires_at, now });
    }
    let asked = invoice.amount_milli_satoshis().map(Msat);
    if asked != Some(expected_amount) {
        return Err(LnurlVerifyError::Amount {
            expected: expected_amount,
            got: asked,
        });
    }
    if let Bolt11InvoiceDescriptionRef::Hash(hash) = invoice.description() {
        let got = hash.0.to_byte_array();
        if got != expected_metadata_hash {
            return Err(LnurlVerifyError::DescriptionHash {
                expected: expected_metadata_hash,
                got,
            });
        }
    }
    // Through `scan`, so a caller that persists the text can always read it back.
    scan(pr, network, now).map_err(LnurlVerifyError::Unpayable)
}

#[cfg(test)]
mod tests {
    use bitcoin::bech32::{self, Hrp};
    use bitcoin::secp256k1::{Secp256k1, SecretKey};
    use lightning::types::payment::{PaymentHash, PaymentSecret};
    use lightning_invoice::{Currency, InvoiceBuilder, Sha256};
    use proptest::prelude::*;

    use super::*;

    const ISSUED: Duration = Duration::from_hours(500_000);
    const NOW: Duration = ISSUED.saturating_add(Duration::from_mins(1));
    const EXPIRY: Duration = Duration::from_secs(3_600);
    const METADATA: &str = r#"[["text/plain","coffee"]]"#;

    fn encode(url: &str) -> String {
        bech32::encode::<Lud01>(Hrp::parse("lnurl").unwrap(), url.as_bytes()).unwrap()
    }

    #[test]
    fn an_address_is_lowercased_and_requested_over_https() {
        let address: LightningAddress = "Alice+Tips@Example.COM".parse().unwrap();
        assert_eq!(address.to_string(), "alice+tips@example.com");
        for network in Network::ALL {
            assert_eq!(
                address.request_url(network),
                "https://example.com/.well-known/lnurlp/alice+tips"
            );
        }
    }

    #[test]
    fn a_bare_domain_is_the_default_identifier() {
        let address: LightningAddress = "@example.com".parse().unwrap();
        assert_eq!(address.to_string(), "_@example.com");
    }

    #[test]
    fn a_loopback_address_is_cleartext_only_on_regtest() {
        for domain in ["127.0.0.1:8080", "localhost"] {
            let address: LightningAddress = format!("a@{domain}").parse().unwrap();
            assert_eq!(
                address.request_url(Network::Regtest),
                format!("http://{domain}/.well-known/lnurlp/a")
            );
            assert_eq!(
                address.request_url(Network::Signet),
                format!("https://{domain}/.well-known/lnurlp/a")
            );
        }
    }

    #[test]
    fn a_bip_353_name_is_told_apart() {
        assert_eq!(
            "\u{20bf}alice@example.com".parse::<LnurlTarget>(),
            Err(LnurlTargetError::Bip353Unsupported)
        );
    }

    #[test]
    fn an_address_that_could_name_another_url_is_refused() {
        use LnurlTargetError::{Domain, NotATarget, Username};
        let cases = [
            ("alice", NotATarget),
            ("al ice@example.com", Username),
            ("al/ice@example.com", Username),
            ("..@example.com", Username),
            ("\u{e9}@example.com", Username),
            ("a@", Domain(UrlError::Host)),
            ("a@-example.com", Domain(UrlError::Host)),
            ("a@example-.com", Domain(UrlError::Host)),
            ("a@example..com", Domain(UrlError::Host)),
            ("a@example.com.", Domain(UrlError::Host)),
            ("a@exam ple.com", Domain(UrlError::Host)),
            ("a@example.com/x", Domain(UrlError::Host)),
            ("a@example.com?x", Domain(UrlError::Host)),
            ("a@b@example.com", Domain(UrlError::Credentials)),
            ("a@example.ONION", Domain(UrlError::Onion)),
            ("a@example.com:0", Domain(UrlError::Port)),
            ("a@example.com:65536", Domain(UrlError::Port)),
        ];
        for (text, expected) in cases {
            assert_eq!(text.parse::<LightningAddress>(), Err(expected), "{text}");
        }
    }

    #[test]
    fn an_lnurl_parses_in_either_case_and_behind_lightning() {
        let url = "https://example.com/pay?q=1";
        let lower = encode(url);
        let upper = lower.to_ascii_uppercase();
        for text in [
            lower.clone(),
            upper.clone(),
            format!("lightning:{lower}"),
            format!("LIGHTNING:{upper}"),
        ] {
            let target: LnurlTarget = text.parse().unwrap();
            assert_eq!(target.to_string(), lower);
            assert_eq!(target.request_url(Network::Signet), Ok(url.to_string()));
        }
    }

    #[test]
    fn an_lnurl_longer_than_bech32s_usual_cap_parses() {
        let url = format!("https://example.com/{}", "a".repeat(900));
        let target: LnurlTarget = encode(&url).parse().unwrap();
        assert_eq!(target.request_url(Network::Signet), Ok(url));
    }

    #[test]
    fn a_damaged_or_mixed_case_lnurl_is_refused() {
        let encoded = encode("https://example.com/pay");
        let mixed = encoded.replacen("lnurl", "LNurl", 1);
        let damaged = format!("{encoded}q");
        for text in [mixed, damaged] {
            assert!(matches!(
                text.parse::<LnurlTarget>(),
                Err(LnurlTargetError::Encoding(_))
            ));
        }
    }

    #[test]
    fn an_lnurl_to_a_url_the_wallet_does_not_request_is_refused() {
        let cases = [
            ("http://example.com/pay", UrlError::Cleartext),
            ("http://127.0.0.1@example.com/pay", UrlError::Credentials),
            ("http://localhost.example.com/pay", UrlError::Cleartext),
            ("https://user@example.com/pay", UrlError::Credentials),
            ("https://example.com/pay#x", UrlError::Fragment),
            ("https://example.onion/pay", UrlError::Onion),
            ("https://example.com\\@evil.com/", UrlError::Character),
            ("https:///pay", UrlError::Host),
            ("ftp://example.com/pay", UrlError::Scheme),
            ("example.com/pay", UrlError::Scheme),
        ];
        for (url, expected) in cases {
            assert_eq!(
                encode(url).parse::<LnurlTarget>(),
                Err(LnurlTargetError::Url(expected)),
                "{url}"
            );
        }
    }

    #[test]
    fn a_cleartext_loopback_url_is_requested_only_on_regtest() {
        let target: LnurlTarget = encode("http://127.0.0.1:8080/pay").parse().unwrap();
        assert_eq!(
            target.request_url(Network::Regtest),
            Ok("http://127.0.0.1:8080/pay".to_string())
        );
        assert_eq!(
            target.request_url(Network::Signet),
            Err(UrlError::Cleartext)
        );
        assert_eq!(
            CallbackUrl::new("http://localhost/cb", Network::Signet),
            Err(UrlError::Cleartext)
        );
    }

    #[test]
    fn the_amount_joins_the_callbacks_query() {
        for (callback, expected) in [
            ("https://a.com/cb", "https://a.com/cb?amount=7"),
            ("https://a.com/cb?", "https://a.com/cb?amount=7"),
            ("https://a.com/cb?k=1", "https://a.com/cb?k=1&amount=7"),
            ("https://a.com/cb?k=1&", "https://a.com/cb?k=1&amount=7"),
        ] {
            let callback = CallbackUrl::new(callback, Network::Signet).unwrap();
            assert_eq!(callback.build_callback_url(Msat(7)), expected);
        }
    }

    fn request() -> PayRequest<'static> {
        PayRequest {
            tag: "payRequest",
            callback: "https://example.com/cb",
            min_sendable: Msat(1_000),
            max_sendable: Msat(2_000),
            metadata: METADATA,
            description: Some("coffee".to_string()),
            mandatory_payer_data: false,
        }
    }

    #[test]
    fn a_pay_request_is_hashed_over_its_raw_metadata() {
        let params = LnurlPayParams::new(request(), Network::Signet).unwrap();
        assert_eq!(
            params.metadata_hash(),
            sha256::Hash::hash(METADATA.as_bytes()).to_byte_array()
        );
        assert_eq!(params.description(), "coffee");
        assert_eq!(
            (params.min_sendable(), params.max_sendable()),
            (Msat(1_000), Msat(2_000))
        );
    }

    #[test]
    fn a_callback_is_built_only_for_an_amount_the_service_takes() {
        let params = LnurlPayParams::new(request(), Network::Signet).unwrap();
        for amount in [1_000, 2_000] {
            assert_eq!(
                params.callback_url(Msat(amount)),
                Ok(format!("https://example.com/cb?amount={amount}"))
            );
        }
        for amount in [999, 2_001] {
            assert_eq!(
                params.callback_url(Msat(amount)),
                Err(OutsideSendable {
                    amount: Msat(amount),
                    min: Msat(1_000),
                    max: Msat(2_000),
                })
            );
        }
    }

    #[test]
    fn a_pay_request_the_wallet_cannot_pay_is_refused() {
        use LnurlParamsError as E;
        let range = |min, max| PayRequest {
            min_sendable: Msat(min),
            max_sendable: Msat(max),
            ..request()
        };
        let cases = [
            (
                PayRequest {
                    tag: "withdrawRequest",
                    ..request()
                },
                E::Tag("withdrawRequest".to_string()),
            ),
            (
                range(0, 2),
                E::Sendable {
                    min: Msat(0),
                    max: Msat(2),
                },
            ),
            (
                range(3, 2),
                E::Sendable {
                    min: Msat(3),
                    max: Msat(2),
                },
            ),
            (
                PayRequest {
                    mandatory_payer_data: true,
                    ..request()
                },
                E::MandatoryPayerData,
            ),
            (
                PayRequest {
                    description: None,
                    ..request()
                },
                E::NoDescription,
            ),
            (
                PayRequest {
                    description: Some(String::new()),
                    ..request()
                },
                E::NoDescription,
            ),
            (
                PayRequest {
                    callback: "http://example.com/cb",
                    ..request()
                },
                E::Callback(UrlError::Cleartext),
            ),
        ];
        for (request, expected) in cases {
            assert_eq!(LnurlPayParams::new(request, Network::Signet), Err(expected));
        }
    }

    fn invoice(currency: Currency, amount: Option<u64>, hash: Option<[u8; 32]>) -> String {
        let secp = Secp256k1::new();
        let key = SecretKey::from_slice(&[0x42; 32]).unwrap();
        let builder = InvoiceBuilder::new(currency);
        let builder = match hash {
            None => builder.description("coffee".to_string()),
            Some(hash) => {
                builder.invoice_description(lightning_invoice::Bolt11InvoiceDescription::Hash(
                    Sha256(sha256::Hash::from_byte_array(hash)),
                ))
            }
        }
        .payment_hash(PaymentHash([1; 32]))
        .payment_secret(PaymentSecret([2; 32]))
        .duration_since_epoch(ISSUED)
        .expiry_time(EXPIRY)
        .min_final_cltv_expiry_delta(144);
        let sign = |hash: &_| secp.sign_ecdsa_recoverable(hash, &key);
        match amount {
            None => builder.build_signed(sign),
            Some(amount) => builder.amount_milli_satoshis(amount).build_signed(sign),
        }
        .unwrap()
        .to_string()
    }

    fn verify(pr: &str, now: Duration) -> Result<Payable, LnurlVerifyError> {
        verify_callback_invoice(pr, Msat(5_000), [7; 32], Network::Regtest, now)
    }

    #[test]
    fn an_invoice_of_the_amount_is_payable_with_or_without_the_metadata_hash() {
        for hash in [None, Some([7; 32])] {
            let pr = invoice(Currency::Regtest, Some(5_000), hash);
            let payable = verify(&pr, NOW).unwrap();
            assert_eq!(payable.input(), pr);
            assert_eq!(scan(payable.input(), Network::Regtest, NOW), Ok(payable));
        }
    }

    #[test]
    fn an_invoice_other_than_the_one_asked_for_is_refused() {
        use LnurlVerifyError as E;
        let regtest = |amount| invoice(Currency::Regtest, amount, None);
        for got in [None, Some(4_999), Some(5_001)] {
            assert_eq!(
                verify(&regtest(got), NOW),
                Err(E::Amount {
                    expected: Msat(5_000),
                    got: got.map(Msat),
                })
            );
        }
        assert_eq!(
            verify(&invoice(Currency::Signet, Some(5_000), None), NOW),
            Err(E::Network {
                expected: InvoiceCurrency::Regtest,
                got: InvoiceCurrency::Signet,
            })
        );
        assert_eq!(
            verify(&invoice(Currency::Regtest, Some(5_000), Some([8; 32])), NOW),
            Err(E::DescriptionHash {
                expected: [7; 32],
                got: [8; 32],
            })
        );
        let late = ISSUED + EXPIRY + Duration::from_secs(1);
        assert_eq!(
            verify(&regtest(Some(5_000)), late),
            Err(E::Expired {
                expires_at: ISSUED + EXPIRY,
                now: late,
            })
        );
    }

    #[test]
    fn a_callback_answer_that_is_not_a_bare_invoice_is_refused() {
        let pr = invoice(Currency::Regtest, Some(5_000), None);
        for text in [
            format!("lightning:{pr}"),
            format!("bitcoin:?lightning={pr}"),
            format!(" {pr}"),
            String::new(),
        ] {
            assert!(
                matches!(verify(&text, NOW), Err(LnurlVerifyError::Invoice(_))),
                "{text}"
            );
        }
    }

    proptest! {
        #[test]
        fn no_text_panics_the_target_parser_and_what_parses_round_trips(
            text in prop_oneof![
                ".{0,40}",
                "(lightning:)?[A-Za-z0-9_.+-]{0,8}@[A-Za-z0-9.:-]{0,16}",
                "(lightning:)?lnurl1[a-z0-9]{0,40}",
            ]
        ) {
            if let Ok(target) = text.parse::<LnurlTarget>() {
                prop_assert_eq!(target.to_string().parse::<LnurlTarget>(), Ok(target));
            }
        }
    }

    #[test]
    fn parse_lnurl_target_trims_and_checks_network_cleartext_rules() {
        let addr = parse_lnurl_target("  Alice@Example.com \n", Network::Signet).unwrap();
        assert_eq!(addr.to_string(), "alice@example.com");

        let loopback_lnurl = encode("http://127.0.0.1:8080/lnurlp/alice");
        assert!(parse_lnurl_target(&format!("  {loopback_lnurl}  "), Network::Regtest).is_ok());
        assert_eq!(
            parse_lnurl_target(&loopback_lnurl, Network::Signet),
            Err(LnurlTargetError::Url(UrlError::Cleartext))
        );
        assert_eq!(
            parse_lnurl_target(" \u{20bf}alice@example.com ", Network::Regtest),
            Err(LnurlTargetError::Bip353Unsupported)
        );
        assert_eq!(
            parse_lnurl_target("not a target", Network::Regtest),
            Err(LnurlTargetError::NotATarget)
        );
    }

    #[test]
    fn probe_amount_picks_smallest_whole_sat_in_range_or_none() {
        let params = |min, max| {
            LnurlPayParams::new(
                PayRequest {
                    tag: "payRequest",
                    callback: "https://example.com/cb",
                    min_sendable: Msat(min),
                    max_sendable: Msat(max),
                    metadata: r#"[["text/plain","pay"]]"#,
                    description: Some("pay".to_string()),
                    mandatory_payer_data: false,
                },
                Network::Signet,
            )
            .unwrap()
        };
        assert_eq!(params(1_000, 10_000).probe_amount(), Some(Msat(1_000)));
        assert_eq!(params(1, 1_000).probe_amount(), Some(Msat(1_000)));
        assert_eq!(params(1_001, 2_000).probe_amount(), Some(Msat(2_000)));
        assert_eq!(params(1, 999).probe_amount(), None);
        assert_eq!(params(1_001, 1_999).probe_amount(), None);
        assert_eq!(params(u64::MAX, u64::MAX).probe_amount(), None);
    }
}
