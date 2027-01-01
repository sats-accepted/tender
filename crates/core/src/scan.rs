//! Spec 01, Invoices and sends: text a payer scanned or pasted, parsed to the BOLT11 invoice a
//! send pays, or why the wallet cannot pay it. Spec 03, The CLI: the same text, parsed to an invoice
//! or an on-chain address. Spec 01, Invoices and sends: or to a target an LNURL-pay service
//! turns into an invoice.

use std::cell::Cell;
use std::fmt;
use std::future::{Future, ready};
use std::pin::pin;
use std::str::FromStr;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use bitcoin::Address;
use bitcoin::address::NetworkUnchecked;
use bitcoin::constants::ChainHash;
use bitcoin_payment_instructions::amount::Amount;
use bitcoin_payment_instructions::hrn_resolution::{
    HrnResolutionFuture, HrnResolver, HumanReadableName, LNURLResolutionFuture,
};
use bitcoin_payment_instructions::{
    OtherNetwork, ParseError, PaymentInstructions, PaymentMethod, PossiblyResolvedPaymentMethod,
    ark, cashu,
};
use lightning::offers::parse::Bolt12ParseError;
use lightning::types::payment::PaymentHash;
use lightning_invoice::{
    Bolt11Invoice, Bolt11InvoiceDescriptionRef, Currency, ParseOrSemanticError,
};

use crate::amount::Sat;
use crate::error::ErrorKind;
use crate::lnurl::{LnurlTarget, LnurlTargetError, UrlError, parse_lnurl_target};
use crate::network::Network;

impl From<Network> for bitcoin::Network {
    fn from(network: Network) -> Self {
        match network {
            Network::Regtest => Self::Regtest,
            Network::Signet => Self::Signet,
        }
    }
}

/// A way to pay that the wallet does not support.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Method {
    Bark,
    /// A BIP 353 name, written with a bitcoin sign.
    Bip353,
    Cashu,
    /// A Lightning Address, or a name the parser reads, which a send does not resolve.
    HumanReadableName,
    Lnurl,
}

impl fmt::Display for Method {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Bark => "Bark",
            Self::Bip353 => "a BIP 353 name",
            Self::Cashu => "Cashu",
            Self::HumanReadableName => "a human-readable name",
            Self::Lnurl => "LNURL",
        })
    }
}

/// A BOLT 11 invoice's currency, as its prefix names it: `bc`, `tb`, `bcrt`, `tbs` or `sb`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InvoiceCurrency {
    Bitcoin,
    BitcoinTestnet,
    Regtest,
    Signet,
    Simnet,
}

impl From<Currency> for InvoiceCurrency {
    fn from(currency: Currency) -> Self {
        match currency {
            Currency::Bitcoin => Self::Bitcoin,
            Currency::BitcoinTestnet => Self::BitcoinTestnet,
            Currency::Regtest => Self::Regtest,
            Currency::Signet => Self::Signet,
            Currency::Simnet => Self::Simnet,
        }
    }
}

impl From<Network> for InvoiceCurrency {
    fn from(network: Network) -> Self {
        match network {
            Network::Regtest => Self::Regtest,
            Network::Signet => Self::Signet,
        }
    }
}

impl fmt::Display for InvoiceCurrency {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Bitcoin => "bc",
            Self::BitcoinTestnet => "tb",
            Self::Regtest => "bcrt",
            Self::Signet => "tbs",
            Self::Simnet => "sb",
        })
    }
}

/// What the parser was given for another network than the wallet's.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Found {
    Bark {
        testnet: bool,
    },
    Bolt11(InvoiceCurrency),
    Bolt12(Vec<ChainHash>),
    /// One encoding can be valid on several networks.
    OnChain(Address<NetworkUnchecked>),
}

impl From<OtherNetwork> for Found {
    fn from(other: OtherNetwork) -> Self {
        match other {
            OtherNetwork::Bark { testnet } => Self::Bark { testnet },
            OtherNetwork::Bolt11(currency) => Self::Bolt11(currency.into()),
            OtherNetwork::Bolt12(chains) => Self::Bolt12(chains),
            OtherNetwork::OnChain(address) => Self::OnChain(address),
        }
    }
}

impl fmt::Display for Found {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bark { testnet: false } => f.write_str("a Bark address of mainnet"),
            Self::Bark { testnet: true } => f.write_str("a Bark address of the test networks"),
            Self::Bolt11(currency) => write!(f, "a BOLT 11 invoice of currency {currency}"),
            Self::Bolt12(chains) => {
                let chains: Vec<String> = chains.iter().map(ToString::to_string).collect();
                write!(f, "a BOLT 12 offer for chains {}", chains.join(", "))
            }
            Self::OnChain(address) => write!(f, "the address {}", address.assume_checked_ref()),
        }
    }
}

/// Why text is not a valid Bark address.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum BarkAddress {
    #[error("it is not valid Bech32m")]
    Bech32,
    #[error("it has no version")]
    Empty,
    #[error("its prefix is neither ark nor tark")]
    Hrp,
    #[error("{0}")]
    Invalid(&'static str),
    #[error("its version is unknown")]
    UnknownVersion,
}

impl From<ark::ParseAddressError> for BarkAddress {
    fn from(error: ark::ParseAddressError) -> Self {
        match error {
            ark::ParseAddressError::Bech32 => Self::Bech32,
            ark::ParseAddressError::Empty => Self::Empty,
            ark::ParseAddressError::Hrp => Self::Hrp,
            ark::ParseAddressError::Invalid(why) => Self::Invalid(why),
            ark::ParseAddressError::UnknownVersion => Self::UnknownVersion,
        }
    }
}

/// Why text is not a valid Cashu payment request.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum CashuRequest {
    #[error("it is not valid Bech32m")]
    Bech32,
    #[error("a field or the whole has an invalid length")]
    Length,
    #[error("its prefix is not creqb")]
    Prefix,
    #[error("its TLV structure is invalid")]
    Structure,
    #[error("its spending condition kind {0} is unknown")]
    UnknownKind(u8),
    #[error("a string field is not valid UTF-8")]
    Utf8,
}

impl From<cashu::Error> for CashuRequest {
    fn from(error: cashu::Error) -> Self {
        match error {
            cashu::Error::Bech32 => Self::Bech32,
            cashu::Error::InvalidLength => Self::Length,
            cashu::Error::InvalidPrefix => Self::Prefix,
            cashu::Error::InvalidStructure => Self::Structure,
            cashu::Error::InvalidUtf8 => Self::Utf8,
            cashu::Error::UnknownKind(kind) => Self::UnknownKind(kind),
        }
    }
}

/// Why the text does not parse as payment instructions.
#[derive(Debug, thiserror::Error)]
#[cfg_attr(test, derive(PartialEq))]
pub enum Malformed {
    #[error("not a valid Bark address: {0}")]
    Bark(BarkAddress),
    #[error("not a valid BOLT 11 invoice")]
    Bolt11(#[source] ParseOrSemanticError),
    #[error("not a valid BOLT 12 offer: {0:?}")]
    Bolt12(Bolt12ParseError),
    #[error("not a valid Cashu payment request: {0}")]
    Cashu(CashuRequest),
    #[error("{0}")]
    Instructions(&'static str),
    #[error("not a valid LNURL: {0}")]
    Lnurl(&'static str),
    #[error("not a valid on-chain address")]
    OnChain(#[source] bitcoin::address::ParseError),
    #[error("of no form the parser knows")]
    Unrecognized,
}

/// What bitcoin-payment-instructions broke of what [`scan`] relies on at the pinned rev.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ParserContract {
    /// It returned instructions with no method in them.
    NoMethod,
    /// Its parse awaited something other than the wallet's resolver, which is always ready.
    Pending,
    /// It reported a failed resolution the wallet's resolver was never asked for.
    UnrecordedResolution,
}

impl fmt::Display for ParserContract {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NoMethod => "it returned instructions with no method",
            Self::Pending => "its parse did not finish on its first poll",
            Self::UnrecordedResolution => "it reported a resolution that was never asked for",
        })
    }
}

/// Why scanned text names nothing the wallet can pay. `input` is the text trimmed.
#[derive(Debug, thiserror::Error)]
#[cfg_attr(test, derive(PartialEq))]
pub enum ScanError {
    /// A BOLT 12 offer, bare or as `lno=`, and no BOLT11 beside it.
    #[error("{input:?} is a BOLT 12 offer, which the wallet cannot pay yet")]
    Bolt12 { input: String },
    /// A BOLT11 in the text expired at `expires_at`, before `now`, both since the Unix epoch;
    /// `retry_set` chooses the text's first BOLT11, the one it pays.
    #[error(
        "{input:?} holds an invoice that expired {} s after the Unix epoch, before {} s",
        .expires_at.as_secs(),
        .now.as_secs()
    )]
    Expired {
        input: String,
        retry_set: RetrySet,
        expires_at: Duration,
        now: Duration,
    },
    /// The parser's own clock refused the text, which only its `std` feature turns on; it names
    /// no invoice.
    #[error("{input:?} holds an invoice that has expired, by the parser's clock")]
    ExpiredByParser { input: String },
    /// BIP 321 parts disagree, as the parser judges them.
    #[error("the payment methods in {input:?} disagree: {why}")]
    Inconsistent { input: String, why: &'static str },
    #[error("{input:?} does not parse as payment instructions")]
    Malformed {
        input: String,
        #[source]
        cause: Malformed,
    },
    /// An address, bare or in a URI, with no Lightning method beside it; only from [`scan`], as
    /// [`destination`] takes one.
    #[error("{input:?} is paid only on chain, which the wallet cannot send to yet")]
    OnChainOnly { input: String },
    #[error(
        "parsing {input:?}: bitcoin-payment-instructions broke what the wallet relies on: {broke}"
    )]
    Parser {
        input: String,
        broke: ParserContract,
    },
    /// A BIP 321 `req-` parameter the wallet does not implement, which makes the URI invalid.
    #[error("{input:?} requires a BIP 321 parameter the wallet does not implement")]
    RequiredParameter { input: String },
    #[error("{input:?} is paid by {method}, which the wallet does not support")]
    UnsupportedMethod { input: String, method: Method },
    #[error("{input:?} holds {found}, not of {network}, the wallet's network")]
    WrongNetwork {
        input: String,
        network: Network,
        found: Found,
    },
}

impl ScanError {
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::Bolt12 { .. }
            | Self::Expired { .. }
            | Self::ExpiredByParser { .. }
            | Self::Inconsistent { .. }
            | Self::Malformed { .. }
            | Self::OnChainOnly { .. }
            | Self::RequiredParameter { .. }
            | Self::UnsupportedMethod { .. }
            | Self::WrongNetwork { .. } => ErrorKind::Rule,
            Self::Parser { .. } => ErrorKind::Internal,
        }
    }
}

/// The payment hash of every BOLT11 invoice in a scanned text's raw text: the invoice the text
/// pays first, then the others in the order they appear, each once.
///
/// Only [`destination`] builds one:
///
/// ```compile_fail,E0451
/// use tender_core::scan::RetrySet;
/// use lightning::types::payment::PaymentHash;
/// let _ = RetrySet { chosen: PaymentHash([1; 32]), others: Vec::new() };
/// ```
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RetrySet {
    chosen: PaymentHash,
    others: Vec<PaymentHash>,
}

impl RetrySet {
    fn of(chosen: PaymentHash, text: &str) -> Self {
        let others = text
            .split(|c: char| matches!(c, ':' | '?' | '&' | '=' | '#') || c.is_whitespace())
            .filter_map(|token| Bolt11Invoice::from_str(token).ok())
            .map(|invoice| invoice.payment_hash())
            .filter(|hash| *hash != chosen)
            .fold(Vec::new(), |mut others, hash| {
                if !others.contains(&hash) {
                    others.push(hash);
                }
                others
            });
        Self { chosen, others }
    }

    /// The payment hash of the invoice the text pays.
    pub fn chosen(&self) -> PaymentHash {
        self.chosen
    }

    /// Every hash in the set, the chosen one first.
    pub fn hashes(&self) -> impl Iterator<Item = PaymentHash> + '_ {
        std::iter::once(self.chosen).chain(self.others.iter().copied())
    }
}

/// A BOLT11 invoice the wallet can pay, with the text it was scanned from and that text's
/// [`RetrySet`]; only [`destination`] builds one, so the set is always the invoice's text's.
///
/// ```compile_fail,E0451
/// fn pair(payable: tender_core::scan::Payable, other: tender_core::scan::Payable) {
///     let _ = tender_core::scan::Payable { retry_set: other.retry_set().clone(), ..payable };
/// }
/// ```
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Payable {
    input: String,
    invoice: Bolt11Invoice,
    retry_set: RetrySet,
}

impl Payable {
    /// The text as scanned, trimmed.
    pub fn input(&self) -> &str {
        &self.input
    }

    pub fn invoice(&self) -> &Bolt11Invoice {
        &self.invoice
    }

    pub fn into_invoice(self) -> Bolt11Invoice {
        self.invoice
    }

    pub fn retry_set(&self) -> &RetrySet {
        &self.retry_set
    }
}

/// An on-chain address of the wallet's network, with the amount its text asks for; only
/// [`destination`] builds one.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OnchainPayee {
    address: Address,
    asked: Option<Sat>,
}

impl OnchainPayee {
    pub fn address(&self) -> &Address {
        &self.address
    }

    /// A BIP 321 URI's `amount=`, which can be zero; `None` where the text names none.
    pub fn asked(&self) -> Option<Sat> {
        self.asked
    }
}

/// What a payer's text names to pay.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Destination {
    Bolt11(Payable),
    Lnurl(LnurlTarget),
    OnChain(OnchainPayee),
}

/// The description as its maker gave it, which the description's `Display` would alter; empty
/// where the invoice holds only its hash.
pub fn description_of(invoice: &Bolt11Invoice) -> String {
    match invoice.description() {
        Bolt11InvoiceDescriptionRef::Direct(description) => description.as_inner().0.clone(),
        Bolt11InvoiceDescriptionRef::Hash(_) => String::new(),
    }
}

/// A resolver that resolves nothing, recording what it was asked to resolve.
#[derive(Default)]
struct Refuse {
    asked: Cell<Option<Method>>,
}

const REFUSED: &str = "the wallet resolves no names and no LNURL";

impl HrnResolver for Refuse {
    fn resolve_hrn<'a>(&'a self, _: &'a HumanReadableName) -> HrnResolutionFuture<'a> {
        self.asked.set(Some(Method::HumanReadableName));
        Box::pin(ready(Err(REFUSED)))
    }

    fn resolve_lnurl<'a>(&'a self, _: &'a str) -> HrnResolutionFuture<'a> {
        self.asked.set(Some(Method::Lnurl));
        Box::pin(ready(Err(REFUSED)))
    }

    fn resolve_lnurl_to_invoice(
        &self,
        _: String,
        _: Amount,
        _: [u8; 32],
    ) -> LNURLResolutionFuture<'_> {
        self.asked.set(Some(Method::Lnurl));
        Box::pin(ready(Err(REFUSED)))
    }
}

/// Projects a parsed [`Destination`] to its [`Payable`] BOLT11 invoice, refusing other
/// destinations with the same [`ScanError`] variants as [`scan`]. `input` should be trimmed.
///
/// # Errors
///
/// `dest` is an LNURL target or an on-chain payee rather than a BOLT11 invoice.
pub fn payable_from_destination(input: &str, dest: Destination) -> Result<Payable, ScanError> {
    let unsupported = |method| {
        Err(ScanError::UnsupportedMethod {
            input: input.to_string(),
            method,
        })
    };
    match dest {
        Destination::Bolt11(payable) => Ok(payable),
        Destination::Lnurl(LnurlTarget::Address(_)) => unsupported(Method::HumanReadableName),
        Destination::Lnurl(LnurlTarget::Url(_)) => unsupported(Method::Lnurl),
        Destination::OnChain(_) => Err(ScanError::OnChainOnly {
            input: input.to_string(),
        }),
    }
}

/// The BOLT11 invoice that `text`, as a payer scanned or pasted it, pays: bare, behind
/// `lightning:`, or in a BIP 321 `bitcoin:` URI's `lightning=`, surrounding whitespace trimmed.
/// Every method in the text is validated, and every BOLT11 in it must be of `network` and
/// unexpired at `now` (since the Unix epoch); then the first BOLT11 is the one returned, with
/// the text's [`RetrySet`].
///
/// # Errors
///
/// The text holds no BOLT11 (an offer, an address or another method), does not parse, is of
/// another network, has an expired invoice, has parts that disagree or requires a parameter the
/// wallet does not implement.
pub fn scan(text: &str, network: Network, now: Duration) -> Result<Payable, ScanError> {
    let input = text.trim();
    payable_from_destination(input, destination(input, network, now)?)
}

/// What `text`, as a payer scanned or pasted it, pays: the BOLT11 invoice [`scan`] finds in it,
/// else its first on-chain address, bare or in a BIP 321 `bitcoin:` URI with no BOLT 12 offer. Text
/// that is wholly a Lightning Address or an LNURL, bare or behind `lightning:`, is that target,
/// which nothing here resolves.
///
/// # Errors
///
/// As [`scan`], but never [`ScanError::OnChainOnly`].
pub fn destination(text: &str, network: Network, now: Duration) -> Result<Destination, ScanError> {
    let input = text.trim();
    let malformed = |why| {
        Err(ScanError::Malformed {
            input: input.to_string(),
            cause: Malformed::Lnurl(why),
        })
    };
    match parse_lnurl_target(input, network) {
        Err(LnurlTargetError::Bip353Unsupported) => Err(ScanError::UnsupportedMethod {
            input: input.to_string(),
            method: Method::Bip353,
        }),
        Err(LnurlTargetError::Encoding(_)) => malformed("it is not valid bech32"),
        Err(LnurlTargetError::NotUtf8) => malformed("it does not decode to UTF-8"),
        Err(LnurlTargetError::Url(error)) => malformed(refused_url(error)),
        Err(
            LnurlTargetError::Domain(_) | LnurlTargetError::NotATarget | LnurlTargetError::Username,
        ) => instructed(input, network, now),
        Ok(target) => Ok(Destination::Lnurl(target)),
    }
}

/// Why an LNURL's URL is refused, as [`Malformed::Lnurl`] holds it.
fn refused_url(error: UrlError) -> &'static str {
    match error {
        UrlError::Character => "its URL holds a character a URL cannot",
        UrlError::Cleartext => "it names a cleartext http URL",
        UrlError::Credentials => "its URL holds credentials",
        UrlError::Fragment => "its URL has a fragment",
        UrlError::Host => "its URL's host is not a name or an IPv4 address",
        UrlError::Onion => "it names an onion service",
        UrlError::Port => "its URL's port is not a port",
        UrlError::Scheme => "its URL is neither http nor https",
    }
}

/// What bitcoin-payment-instructions reads in `input`; never [`Destination::Lnurl`].
fn instructed(input: &str, network: Network, now: Duration) -> Result<Destination, ScanError> {
    let refuse = Refuse::default();
    let parsing = pin!(PaymentInstructions::parse(
        input,
        network.into(),
        &refuse,
        false
    ));
    match parsing.poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Pending => Err(ScanError::Parser {
            input: input.to_string(),
            broke: ParserContract::Pending,
        }),
        Poll::Ready(Err(error)) => Err(refused(input, network, refuse.asked.get(), error)),
        Poll::Ready(Ok(instructions)) => payee(input, now, &instructions),
    }
}

/// A method of parsed instructions; `None` for an LNURL-pay one, which has none until resolved.
fn methods(instructions: &PaymentInstructions) -> Vec<Option<&PaymentMethod>> {
    match instructions {
        PaymentInstructions::ConfigurableAmount(configurable) => configurable
            .methods()
            .map(|method| match method {
                PossiblyResolvedPaymentMethod::LNURLPay { .. } => None,
                PossiblyResolvedPaymentMethod::Resolved(method) => Some(method),
            })
            .collect(),
        PaymentInstructions::FixedAmount(fixed) => fixed.methods().iter().map(Some).collect(),
    }
}

/// What the text's `amount=` asks to be paid on chain, in whole satoshis as the parser reads it.
fn onchain_asked(instructions: &PaymentInstructions) -> Option<Sat> {
    match instructions {
        PaymentInstructions::ConfigurableAmount(_) => None,
        PaymentInstructions::FixedAmount(fixed) => fixed
            .onchain_payment_amount()
            .map(|amount| Sat(amount.sats_rounding_up())),
    }
}

fn payee(
    input: &str,
    now: Duration,
    instructions: &PaymentInstructions,
) -> Result<Destination, ScanError> {
    let methods = methods(instructions);
    let invoices: Vec<&Bolt11Invoice> = methods
        .iter()
        .flatten()
        .filter_map(|method| match method {
            PaymentMethod::LightningBolt11(invoice) => Some(invoice),
            PaymentMethod::Bark(_)
            | PaymentMethod::Cashu(_)
            | PaymentMethod::LightningBolt12(_)
            | PaymentMethod::OnChain(_) => None,
        })
        .collect();
    let Some(&first) = invoices.first() else {
        return onchain(input, &methods, onchain_asked(instructions));
    };
    let expired = invoices
        .iter()
        .find_map(|invoice| invoice.expires_at().filter(|&at| at < now));
    let retry_set = RetrySet::of(first.payment_hash(), input);
    match expired {
        None => Ok(Destination::Bolt11(Payable {
            input: input.to_string(),
            invoice: first.clone(),
            retry_set,
        })),
        Some(expires_at) => Err(ScanError::Expired {
            input: input.to_string(),
            retry_set,
            expires_at,
            now,
        }),
    }
}

/// The address of instructions with no BOLT11, unless an offer is beside it; with no address, they
/// are refused for the first other method.
fn onchain(
    input: &str,
    methods: &[Option<&PaymentMethod>],
    asked: Option<Sat>,
) -> Result<Destination, ScanError> {
    let input = input.to_string();
    let is_offer = |method: &&PaymentMethod| matches!(method, PaymentMethod::LightningBolt12(_));
    if methods.iter().flatten().any(is_offer) {
        return Err(ScanError::Bolt12 { input });
    }
    let address = methods.iter().flatten().find_map(|method| match method {
        PaymentMethod::OnChain(address) => Some(address.clone()),
        PaymentMethod::Bark(_)
        | PaymentMethod::Cashu(_)
        | PaymentMethod::LightningBolt11(_)
        | PaymentMethod::LightningBolt12(_) => None,
    });
    if let Some(address) = address {
        return Ok(Destination::OnChain(OnchainPayee { address, asked }));
    }
    let other = methods.iter().find_map(|method| match method {
        None => Some(Method::Lnurl),
        Some(PaymentMethod::Bark(_)) => Some(Method::Bark),
        Some(PaymentMethod::Cashu(_)) => Some(Method::Cashu),
        Some(
            PaymentMethod::LightningBolt11(_)
            | PaymentMethod::LightningBolt12(_)
            | PaymentMethod::OnChain(_),
        ) => None,
    });
    Err(match other {
        None => ScanError::Parser {
            input,
            broke: ParserContract::NoMethod,
        },
        Some(method) => ScanError::UnsupportedMethod { input, method },
    })
}

fn refused(input: &str, network: Network, asked: Option<Method>, error: ParseError) -> ScanError {
    let input = input.to_string();
    let malformed = |cause| ScanError::Malformed {
        input: input.clone(),
        cause,
    };
    match error {
        ParseError::HrnResolutionError(_) => match asked {
            None => ScanError::Parser {
                input,
                broke: ParserContract::UnrecordedResolution,
            },
            Some(method) => ScanError::UnsupportedMethod { input, method },
        },
        ParseError::InconsistentInstructions(why) => ScanError::Inconsistent { input, why },
        ParseError::InstructionsExpired => ScanError::ExpiredByParser { input },
        ParseError::InvalidArk(error) => malformed(Malformed::Bark(error.into())),
        ParseError::InvalidBolt11(error) => malformed(Malformed::Bolt11(error)),
        ParseError::InvalidBolt12(error) => malformed(Malformed::Bolt12(error)),
        ParseError::InvalidCashu(error) => malformed(Malformed::Cashu(error.into())),
        ParseError::InvalidInstructions(why) => malformed(Malformed::Instructions(why)),
        ParseError::InvalidLnurl(why) => malformed(Malformed::Lnurl(why)),
        ParseError::InvalidOnChain(error) => malformed(Malformed::OnChain(error)),
        ParseError::UnknownPaymentInstructions => malformed(Malformed::Unrecognized),
        ParseError::UnknownRequiredParameter => ScanError::RequiredParameter { input },
        ParseError::WrongNetwork(other) => ScanError::WrongNetwork {
            input,
            network,
            found: other.into(),
        },
    }
}

#[cfg(test)]
mod tests {
    use bitcoin::hashes::Hash as _;
    use bitcoin::secp256k1::{PublicKey, Secp256k1, SecretKey};
    use lightning::offers::offer::{Offer, OfferBuilder};
    use lightning::types::payment::{PaymentHash, PaymentSecret};
    use lightning_invoice::{Bolt11ParseError, Currency, Fallback, InvoiceBuilder};
    use proptest::prelude::*;

    use super::*;

    /// When [`Invoice::regtest`] is issued, since the Unix epoch.
    const ISSUED: Duration = Duration::from_hours(500_000);
    /// When every test scans, a minute after [`ISSUED`].
    const NOW: Duration = ISSUED.saturating_add(Duration::from_mins(1));
    const EXPIRY: Duration = Duration::from_secs(3_600);
    /// bitcoin-payment-instructions' reasons, `src/lib.rs:919`, `:991`, `:1025` and `:1029` at `5146cc5`.
    const WHY_AMOUNTS: &str =
        "Had multiple different amounts in lightning payment methods in a BIP 321 bitcoin: URI";
    const WHY_AMOUNTLESS: &str =
        "Had some payment methods in a BIP 321 bitcoin: URI with required amounts, some without";
    const WHY_DIFFERED: &str = "Payment methods differed in ";
    const WHY_FALLBACKS: &str = "On-chain fallbacks from a lightning BOLT 11 invoice and the amount parameter in a BIP 321 bitcoin: URI differed in their amounts";
    const ADDRESS: &str = "bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080";
    const SIGNET_ADDRESS: &str = "tb1p0vztr8q25czuka5u4ta5pqu0h8dxkf72mam89cpg4tg40fm8wgmqp3gv99";
    const TARK: &str = "tark1pwh9vsmezqqpharv69q4z8m6x364d5m5prnmcalcalq9pdmzw0y7mpveck4pcfhezqypczkrrj3lkx5ue4qrf4jc7ztpt9htdttmh2judhqnu7aue8p0y9mq47jn9z";
    const CREQ: &str = "CREQB1QYQQWER9D4HNZV3NQGQQSQQQQQQQQQQRAQPSQQGQQSQQZQG9QQVXSAR5WPEN5TE0D45KUAPWV4UXZMTSD3JJUCM0D5RQQRJRDANXVET9YPCXZ7TDV4H8GXHR3TQ";
    const LNURL: &str = "LNURL1DP68GURN8GHJ7UM9WFMXJCM99E3K7MF0V9CXJ0M385EKVCENXC6R2C35XVUKXEFCV5MKVV34X5EKZD3EV56NYD3HXQURZEPEXEJXXEPNXSCRVWFNV9NXZCN9XQ6XYEFHVGCXXCMYXYMNSERXFQ5FNS";

    struct Invoice {
        currency: Currency,
        hash: u8,
        amount_msat: Option<u64>,
        issued: Duration,
        expiry: Duration,
        /// Whether it names an on-chain fallback address.
        fallback: bool,
    }

    impl Invoice {
        /// A regtest invoice of 2 000 sat, issued a minute before [`NOW`].
        fn regtest() -> Self {
            Self {
                currency: Currency::Regtest,
                hash: 1,
                amount_msat: Some(2_000_000),
                issued: ISSUED,
                expiry: EXPIRY,
                fallback: false,
            }
        }

        fn signed(self) -> Bolt11Invoice {
            let secp = Secp256k1::new();
            let key = SecretKey::from_slice(&[0x42; 32]).unwrap();
            let builder = InvoiceBuilder::new(self.currency)
                .description(String::new())
                .payment_hash(PaymentHash([self.hash; 32]))
                .payment_secret(PaymentSecret([2; 32]))
                .duration_since_epoch(self.issued)
                .expiry_time(self.expiry)
                .min_final_cltv_expiry_delta(144);
            let builder = if self.fallback {
                builder.fallback(Fallback::PubKeyHash(bitcoin::PubkeyHash::from_byte_array(
                    [3; 20],
                )))
            } else {
                builder
            };
            let sign = |hash: &_| secp.sign_ecdsa_recoverable(hash, &key);
            match self.amount_msat {
                None => builder.build_signed(sign),
                Some(amount) => builder.amount_milli_satoshis(amount).build_signed(sign),
            }
            .unwrap()
        }
    }

    fn offer(amount_msat: Option<u64>) -> Offer {
        let key = SecretKey::from_slice(&[0x43; 32]).unwrap();
        let builder = OfferBuilder::new(PublicKey::from_secret_key(&Secp256k1::new(), &key))
            .chain(bitcoin::Network::Regtest);
        match amount_msat {
            None => builder.build(),
            Some(amount) => builder.amount_msats(amount).build(),
        }
        .unwrap()
    }

    fn regtest(text: &str) -> Result<Bolt11Invoice, ScanError> {
        scanned(text).map(|payable| payable.invoice)
    }

    fn scanned(text: &str) -> Result<Payable, ScanError> {
        scan(text, Network::Regtest, NOW)
    }

    /// `text` with its last character changed, which breaks a bech32 checksum.
    fn broken(text: &str) -> String {
        let (kept, last) = text.split_at(text.len() - 1);
        let other = if last.eq_ignore_ascii_case("q") {
            "p"
        } else {
            "q"
        };
        let other = if last.chars().all(|c| c.is_ascii_uppercase()) {
            other.to_uppercase()
        } else {
            other.to_string()
        };
        format!("{kept}{other}")
    }

    #[test]
    fn every_accepted_form_yields_the_same_invoice() {
        let invoice = Invoice::regtest().signed();
        let lower = invoice.to_string();
        let upper = lower.to_uppercase();
        let forms = [lower.clone(), upper.clone()]
            .into_iter()
            .flat_map(|bolt11| {
                let address = if bolt11 == upper {
                    ADDRESS.to_uppercase()
                } else {
                    ADDRESS.to_string()
                };
                [
                    bolt11.clone(),
                    format!("lightning:{bolt11}"),
                    format!("LIGHTNING:{bolt11}"),
                    format!("bitcoin:?lightning={bolt11}"),
                    format!("bitcoin:{address}?lightning={bolt11}"),
                    format!("bitcoin:{address}?amount=0.00002&lightning={bolt11}"),
                    format!("bitcoin:?amount=0.00002&lightning={bolt11}"),
                    format!("BITCOIN:{address}?LIGHTNING={bolt11}"),
                    format!("  bitcoin:?lightning={bolt11}\n"),
                    format!("\t{bolt11} "),
                ]
            });
        for form in forms {
            assert_eq!(regtest(&form).unwrap(), invoice, "{form}");
        }
    }

    #[test]
    fn a_mixed_case_invoice_is_malformed() {
        let bolt11 = Invoice::regtest().signed().to_string();
        let mixed = format!("LN{}", bolt11.get(2..).unwrap());
        let text = format!("lightning:{mixed}");
        let refused = regtest(&text);
        assert!(
            matches!(
                refused,
                Err(ScanError::Malformed {
                    ref input,
                    cause: Malformed::Bolt11(ParseOrSemanticError::ParseError(Bolt11ParseError::Bech32Error(_))),
                }) if *input == text
            ),
            "{refused:?}"
        );
        assert_eq!(
            regtest(&mixed),
            Err(ScanError::Malformed {
                input: mixed.clone(),
                cause: Malformed::Unrecognized,
            })
        );
    }

    #[test]
    fn a_bolt11_beside_an_offer_or_address_is_the_one_paid() {
        let invoice = Invoice::regtest().signed();
        let offer = offer(Some(2_000_000));
        let uri = format!("bitcoin:{ADDRESS}?lno={offer}&lightning={invoice}");
        assert_eq!(regtest(&uri).unwrap(), invoice);
    }

    #[test]
    fn a_later_invoice_of_another_amount_refuses_the_uri() {
        let first = Invoice::regtest().signed();
        let second = Invoice {
            hash: 2,
            amount_msat: Some(3_000_000),
            ..Invoice::regtest()
        }
        .signed();
        let uri = format!("bitcoin:?lightning={first}&lightning={second}");
        assert_eq!(
            regtest(&uri),
            Err(ScanError::Inconsistent {
                input: uri.clone(),
                why: WHY_AMOUNTS,
            })
        );
    }

    #[test]
    fn a_later_malformed_invoice_refuses_the_uri() {
        let first = Invoice::regtest().signed();
        let uri = format!("bitcoin:?lightning={first}&lightning=lnbcrt1nonsense");
        let refused = regtest(&uri);
        assert!(
            matches!(
                refused,
                Err(ScanError::Malformed {
                    ref input,
                    cause: Malformed::Bolt11(ParseOrSemanticError::ParseError(Bolt11ParseError::Bech32Error(_))),
                }) if *input == uri
            ),
            "{refused:?}"
        );
    }

    #[test]
    fn a_later_invoice_of_another_network_refuses_the_uri() {
        let first = Invoice::regtest().signed();
        let second = Invoice {
            currency: Currency::Signet,
            hash: 2,
            ..Invoice::regtest()
        }
        .signed();
        let uri = format!("bitcoin:?lightning={first}&lightning={second}");
        assert_eq!(
            regtest(&uri),
            Err(ScanError::WrongNetwork {
                input: uri.clone(),
                network: Network::Regtest,
                found: Found::Bolt11(InvoiceCurrency::Signet),
            })
        );
    }

    #[test]
    fn a_later_expired_invoice_refuses_the_uri() {
        let first = Invoice::regtest().signed();
        let issued = NOW.checked_sub(EXPIRY + Duration::from_secs(1)).unwrap();
        let second = Invoice {
            hash: 2,
            issued,
            ..Invoice::regtest()
        }
        .signed();
        let uri = format!("bitcoin:?lightning={first}&lightning={second}");
        assert_eq!(
            regtest(&uri),
            Err(ScanError::Expired {
                input: uri.clone(),
                retry_set: RetrySet {
                    chosen: first.payment_hash(),
                    others: vec![second.payment_hash()],
                },
                expires_at: issued + EXPIRY,
                now: NOW,
            })
        );
    }

    #[test]
    fn of_two_valid_invoices_of_one_amount_the_first_is_paid() {
        let first = Invoice::regtest().signed();
        let second = Invoice {
            hash: 2,
            ..Invoice::regtest()
        }
        .signed();
        let uri = format!("bitcoin:?lightning={first}&lightning={second}");
        assert_eq!(regtest(&uri).unwrap(), first);
    }

    #[test]
    fn a_payable_carries_its_trimmed_text_and_invoice() {
        let invoice = Invoice::regtest().signed();
        let text = format!("  bitcoin:?lightning={invoice}\n");
        let payable = scanned(&text).unwrap();
        assert_eq!(payable.input(), text.trim());
        assert_eq!(payable.invoice(), &invoice);
        assert_eq!(payable.retry_set().chosen(), invoice.payment_hash());
    }

    #[test]
    fn the_retry_set_holds_an_invoice_the_parser_never_read() {
        let a = Invoice::regtest().signed();
        let b = Invoice {
            hash: 2,
            ..Invoice::regtest()
        }
        .signed();
        let uri = format!("bitcoin:?%6Cightning={a}#&lightning={b}");
        let payable = scanned(&uri).unwrap();
        assert_eq!(payable.invoice(), &a);
        assert_eq!(
            payable.retry_set().hashes().collect::<Vec<_>>(),
            vec![a.payment_hash(), b.payment_hash()]
        );
    }

    #[test]
    fn the_retry_set_holds_every_bolt11_in_the_text_once_the_paid_one_first() {
        let paid = Invoice::regtest().signed();
        let other = Invoice {
            hash: 2,
            ..Invoice::regtest()
        }
        .signed();
        let signet = Invoice {
            currency: Currency::Signet,
            hash: 3,
            ..Invoice::regtest()
        }
        .signed();
        let upper = other.to_string().to_uppercase();
        let both = vec![paid.payment_hash(), other.payment_hash()];
        for (text, hashes) in [
            (format!("{paid}"), vec![paid.payment_hash()]),
            (format!("lightning:{paid}"), vec![paid.payment_hash()]),
            (format!("bitcoin:?{other}=1&lightning={paid}"), both.clone()),
            (format!("bitcoin:?lightning={paid}#{other}"), both.clone()),
            (
                format!("bitcoin:?lightning={paid}#pay {other}"),
                both.clone(),
            ),
            (
                format!("bitcoin:?lightning={paid}#lightning:{other}"),
                both.clone(),
            ),
            (format!("bitcoin:?lightning={paid}&x={upper}"), both.clone()),
            (
                format!("bitcoin:?lightning={paid}&lightning={paid}"),
                vec![paid.payment_hash()],
            ),
            (
                format!("bitcoin:?lightning={paid}&x={other}&y={other}"),
                both.clone(),
            ),
            (
                format!("bitcoin:?lightning={paid}&x={other}#{paid}"),
                both.clone(),
            ),
            (
                format!("bitcoin:?lightning={paid}#{signet}"),
                vec![paid.payment_hash(), signet.payment_hash()],
            ),
        ] {
            let payable = scanned(&text).unwrap();
            assert_eq!(
                payable.retry_set().hashes().collect::<Vec<_>>(),
                hashes,
                "{text}"
            );
        }
    }

    #[test]
    fn an_offer_is_refused_as_bolt12() {
        let amountless = offer(None);
        for text in [
            amountless.to_string(),
            offer(Some(2_000_000)).to_string(),
            format!("bitcoin:?lno={amountless}"),
            format!("bitcoin:{ADDRESS}?lno={amountless}"),
        ] {
            assert_eq!(
                regtest(&text),
                Err(ScanError::Bolt12 {
                    input: text.clone()
                })
            );
        }
    }

    #[test]
    fn an_address_alone_is_on_chain_only() {
        for text in [
            ADDRESS.to_string(),
            format!("bitcoin:{ADDRESS}"),
            format!("bitcoin:{ADDRESS}?amount=0.1"),
            format!("bitcoin:{ADDRESS}?tark={TARK}"),
        ] {
            assert_eq!(
                regtest(&text),
                Err(ScanError::OnChainOnly {
                    input: text.clone()
                })
            );
        }
    }

    fn named(text: &str) -> Result<Destination, ScanError> {
        destination(text, Network::Regtest, NOW)
    }

    #[test]
    fn an_address_with_no_lightning_method_beside_it_is_an_on_chain_destination() {
        let address: Address<NetworkUnchecked> = ADDRESS.parse().unwrap();
        let address = address.require_network(bitcoin::Network::Regtest).unwrap();
        for (text, asked) in [
            (ADDRESS.to_string(), None),
            (format!(" {}\n", ADDRESS.to_uppercase()), None),
            (format!("bitcoin:{ADDRESS}"), None),
            (format!("bitcoin:{ADDRESS}?label=shop"), None),
            (format!("bitcoin:{ADDRESS}?tark={TARK}"), None),
        ] {
            let payee = OnchainPayee {
                address: address.clone(),
                asked,
            };
            assert_eq!(named(&text), Ok(Destination::OnChain(payee)), "{text}");
        }
    }

    #[test]
    fn an_on_chain_destination_carries_the_amount_its_uri_asks_for() {
        for (amount, sats) in [("0.1", 10_000_000), ("0.00000001", 1), ("0", 0)] {
            let text = format!("bitcoin:{ADDRESS}?amount={amount}");
            let Ok(Destination::OnChain(payee)) = named(&text) else {
                panic!("{text} is no on-chain destination");
            };
            assert_eq!(payee.asked(), Some(Sat(sats)), "{text}");
            assert_eq!(payee.address().to_string(), ADDRESS);
        }
    }

    #[test]
    fn of_several_addresses_the_first_is_the_destination() {
        let other = "tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx";
        for (first, second) in [(SIGNET_ADDRESS, other), (other, SIGNET_ADDRESS)] {
            let text = format!("bitcoin:{first}?tb={second}");
            let Ok(Destination::OnChain(payee)) = destination(&text, Network::Signet, NOW) else {
                panic!("{text} is no on-chain destination");
            };
            assert_eq!(payee.address().to_string(), first);
        }
    }

    #[test]
    fn an_invoice_beside_an_address_is_the_destination() {
        let invoice = Invoice::regtest().signed();
        for text in [
            invoice.to_string(),
            format!("bitcoin:{ADDRESS}?lightning={invoice}"),
            format!("bitcoin:{ADDRESS}?amount=0.00002&lightning={invoice}"),
        ] {
            let payable = scanned(&text).unwrap();
            assert_eq!(payable.invoice(), &invoice);
            assert_eq!(named(&text), Ok(Destination::Bolt11(payable)), "{text}");
        }
    }

    #[test]
    fn an_expired_invoice_beside_an_address_never_falls_back_to_the_address() {
        let expired = Invoice {
            issued: NOW.checked_sub(EXPIRY + Duration::from_secs(1)).unwrap(),
            ..Invoice::regtest()
        }
        .signed();
        let refused = named(&format!("bitcoin:{ADDRESS}?lightning={expired}"));
        assert!(
            matches!(refused, Err(ScanError::Expired { .. })),
            "{refused:?}"
        );
    }

    #[test]
    fn an_address_of_another_network_is_no_destination() {
        for text in [
            SIGNET_ADDRESS.to_string(),
            format!("bitcoin:{SIGNET_ADDRESS}?amount=0.1"),
        ] {
            assert_eq!(
                named(&text),
                Err(ScanError::WrongNetwork {
                    input: text.clone(),
                    network: Network::Regtest,
                    found: Found::OnChain(SIGNET_ADDRESS.parse().unwrap()),
                })
            );
        }
    }

    #[test]
    fn what_scan_refuses_for_more_than_being_on_chain_is_no_destination() {
        for text in [
            offer(None).to_string(),
            format!("bitcoin:{ADDRESS}?lno={}", offer(None)),
            format!("bitcoin:{ADDRESS}?req-unknown=1"),
            format!("bitcoin:?creq={CREQ}"),
            "not a payment".to_string(),
        ] {
            let refused = named(&text).unwrap_err();
            assert!(!matches!(refused, ScanError::OnChainOnly { .. }), "{text}");
            assert_eq!(scanned(&text), Err(refused), "{text}");
        }
    }

    #[test]
    fn a_lightning_address_or_lnurl_is_a_destination_scan_still_refuses() {
        for (text, method) in [
            (
                " Alice@Example.com\n".to_string(),
                Method::HumanReadableName,
            ),
            (
                "lightning:alice@example.com".to_string(),
                Method::HumanReadableName,
            ),
            (LNURL.to_string(), Method::Lnurl),
            (format!("LIGHTNING:{LNURL}"), Method::Lnurl),
        ] {
            let trimmed = text.trim().to_string();
            assert_eq!(
                named(&text),
                Ok(Destination::Lnurl(trimmed.parse().unwrap())),
                "{text}"
            );
            assert_eq!(
                scanned(&text),
                Err(ScanError::UnsupportedMethod {
                    input: trimmed,
                    method
                }),
                "{text}"
            );
        }
    }

    #[test]
    fn a_cleartext_lnurl_is_no_destination_off_regtest() {
        let cleartext = bitcoin::bech32::encode::<bitcoin::bech32::Bech32>(
            bitcoin::bech32::Hrp::parse("lnurl").unwrap(),
            b"http://127.0.0.1/pay",
        )
        .unwrap();
        assert!(matches!(
            destination(&cleartext, Network::Regtest, NOW),
            Ok(Destination::Lnurl(_))
        ));
        assert_eq!(
            destination(&cleartext, Network::Signet, NOW),
            Err(ScanError::Malformed {
                input: cleartext,
                cause: Malformed::Lnurl("it names a cleartext http URL"),
            })
        );
    }

    #[test]
    fn a_bip_353_name_is_refused_as_one() {
        for text in [
            "\u{20bf}alice@example.com",
            "lightning:\u{20bf}alice@example.com",
        ] {
            let refused = Err(ScanError::UnsupportedMethod {
                input: text.to_string(),
                method: Method::Bip353,
            });
            assert_eq!(named(text), refused);
            assert_eq!(scanned(text).map(Destination::Bolt11), refused);
        }
    }

    #[test]
    fn a_refused_lnurl_is_malformed_and_says_why() {
        for (url, why) in [
            ("http://example.com/pay", "it names a cleartext http URL"),
            ("https://example.onion/pay", "it names an onion service"),
            ("https://a@example.com/pay", "its URL holds credentials"),
            ("https://example.com/pay#x", "its URL has a fragment"),
        ] {
            let text = bitcoin::bech32::encode::<bitcoin::bech32::Bech32>(
                bitcoin::bech32::Hrp::parse("lnurl").unwrap(),
                url.as_bytes(),
            )
            .unwrap();
            assert_eq!(
                destination(&text, Network::Regtest, NOW),
                Err(ScanError::Malformed {
                    input: text.clone(),
                    cause: Malformed::Lnurl(why),
                }),
                "{url}"
            );
        }
    }

    #[test]
    fn cashu_and_bark_are_unsupported_methods() {
        for (text, method) in [
            (format!("bitcoin:?creq={CREQ}"), Method::Cashu),
            (TARK.to_string(), Method::Bark),
            (format!("bitcoin:?tark={TARK}"), Method::Bark),
        ] {
            assert_eq!(
                regtest(&text),
                Err(ScanError::UnsupportedMethod {
                    input: text.clone(),
                    method
                })
            );
        }
    }

    #[test]
    fn names_and_lnurl_are_unsupported_methods_and_never_resolved() {
        for (text, method) in [
            ("alice@example.com".to_string(), Method::HumanReadableName),
            ("₿alice@example.com".to_string(), Method::Bip353),
            (LNURL.to_string(), Method::Lnurl),
            (format!("lightning:{LNURL}"), Method::Lnurl),
        ] {
            assert_eq!(
                regtest(&text),
                Err(ScanError::UnsupportedMethod {
                    input: text.clone(),
                    method
                })
            );
        }
    }

    #[test]
    fn an_lnurl_beside_the_invoice_leaves_it_payable() {
        let invoice = Invoice::regtest().signed();
        for uri in [
            format!("bitcoin:?lightning={invoice}&label={LNURL}"),
            format!("bitcoin:{ADDRESS}?lightning={invoice}&message={LNURL}"),
        ] {
            assert_eq!(regtest(&uri), Ok(invoice.clone()), "{uri}");
        }
    }

    #[test]
    fn an_lnurl_as_lightning_in_a_uri_is_a_malformed_bolt11() {
        for uri in [
            format!("bitcoin:?lightning={LNURL}"),
            format!("bitcoin:{ADDRESS}?lightning={LNURL}"),
        ] {
            let refused = regtest(&uri);
            assert!(
                matches!(
                    refused,
                    Err(ScanError::Malformed {
                        ref input,
                        cause: Malformed::Bolt11(ParseOrSemanticError::ParseError(Bolt11ParseError::UnknownCurrency)),
                    }) if *input == uri
                ),
                "{refused:?}"
            );
        }
    }

    #[test]
    fn an_lnurl_in_a_parameter_with_no_method_is_ignored() {
        let uri = format!("bitcoin:{ADDRESS}?lnurl={LNURL}");
        assert_eq!(
            regtest(&uri),
            Err(ScanError::OnChainOnly { input: uri.clone() })
        );
        for uri in [
            format!("bitcoin:?lnurl={LNURL}"),
            format!("bitcoin:?label={LNURL}"),
        ] {
            assert_eq!(
                regtest(&uri),
                Err(ScanError::Malformed {
                    input: uri.clone(),
                    cause: Malformed::Unrecognized,
                }),
                "{uri}"
            );
        }
    }

    #[test]
    fn a_broken_bark_address_or_cashu_request_is_malformed_naming_why() {
        for (text, cause) in [
            (
                format!("bitcoin:?tark={}", broken(TARK)),
                Malformed::Bark(BarkAddress::Bech32),
            ),
            (
                format!("bitcoin:?creq={}", broken(CREQ)),
                Malformed::Cashu(CashuRequest::Bech32),
            ),
        ] {
            assert_eq!(
                regtest(&text),
                Err(ScanError::Malformed {
                    input: text.clone(),
                    cause
                })
            );
        }
    }

    #[test]
    fn an_invoice_of_another_network_is_refused_naming_both() {
        let signet = Invoice {
            currency: Currency::Signet,
            ..Invoice::regtest()
        }
        .signed();
        let text = format!("lightning:{signet}");
        assert_eq!(
            regtest(&text),
            Err(ScanError::WrongNetwork {
                input: text.clone(),
                network: Network::Regtest,
                found: Found::Bolt11(InvoiceCurrency::Signet),
            })
        );
        let text = Invoice::regtest().signed().to_string();
        assert_eq!(
            scan(&text, Network::Signet, NOW),
            Err(ScanError::WrongNetwork {
                input: text.clone(),
                network: Network::Signet,
                found: Found::Bolt11(InvoiceCurrency::Regtest),
            })
        );
    }

    #[test]
    fn a_simnet_invoice_is_refused_on_either_network_naming_its_own_currency() {
        let simnet = Invoice {
            currency: Currency::Simnet,
            ..Invoice::regtest()
        }
        .signed();
        let text = simnet.to_string();
        for network in Network::ALL {
            let refused = scan(&text, network, NOW);
            assert_eq!(
                refused,
                Err(ScanError::WrongNetwork {
                    input: text.clone(),
                    network,
                    found: Found::Bolt11(InvoiceCurrency::Simnet),
                })
            );
            assert_eq!(
                refused.unwrap_err().to_string(),
                format!(
                    "{text:?} holds a BOLT 11 invoice of currency sb, not of {network}, the \
                     wallet's network"
                )
            );
        }
    }

    #[test]
    fn an_address_of_another_network_is_refused_naming_it() {
        let found: Address<NetworkUnchecked> = SIGNET_ADDRESS.parse().unwrap();
        for text in [
            SIGNET_ADDRESS.to_string(),
            format!("bitcoin:{SIGNET_ADDRESS}"),
        ] {
            assert_eq!(
                regtest(&text),
                Err(ScanError::WrongNetwork {
                    input: text.clone(),
                    network: Network::Regtest,
                    found: Found::OnChain(found.clone()),
                })
            );
        }
    }

    #[test]
    fn an_invoice_is_expired_only_once_past_its_expiry() {
        let invoice = Invoice::regtest().signed();
        let text = invoice.to_string();
        let expires_at = ISSUED + EXPIRY;
        assert_eq!(
            scan(&text, Network::Regtest, expires_at).map(|payable| payable.invoice),
            Ok(invoice.clone())
        );
        let past = expires_at + Duration::from_secs(1);
        assert_eq!(
            scan(&text, Network::Regtest, past),
            Err(ScanError::Expired {
                input: text.clone(),
                retry_set: RetrySet {
                    chosen: invoice.payment_hash(),
                    others: Vec::new(),
                },
                expires_at,
                now: past,
            })
        );
    }

    #[test]
    fn an_expiry_past_durations_range_never_passes() {
        let invoice = Invoice {
            expiry: Duration::from_secs(u64::MAX),
            ..Invoice::regtest()
        }
        .signed();
        assert_eq!(invoice.expires_at(), None);
        assert_eq!(regtest(&invoice.to_string()), Ok(invoice));
    }

    #[test]
    fn a_required_parameter_refuses_the_uri() {
        let invoice = Invoice::regtest().signed();
        let uri = format!("bitcoin:{ADDRESS}?req-somethingnew=1&lightning={invoice}");
        assert_eq!(
            regtest(&uri),
            Err(ScanError::RequiredParameter { input: uri.clone() })
        );
    }

    #[test]
    fn a_uris_fragment_holds_no_method() {
        let first = Invoice::regtest().signed();
        let second = Invoice {
            hash: 2,
            ..Invoice::regtest()
        }
        .signed();
        for uri in [
            format!("bitcoin:{ADDRESS}?amount=0.00002&label={LNURL}#&lightning={first}"),
            format!("bitcoin:{ADDRESS}?amount=0.00002&label=shop#&lightning={first}"),
        ] {
            assert_eq!(
                regtest(&uri),
                Err(ScanError::OnChainOnly { input: uri.clone() }),
                "{uri}"
            );
        }
        let uri = format!("bitcoin:?label=shop#&lightning={first}");
        assert_eq!(
            regtest(&uri),
            Err(ScanError::Malformed {
                input: uri.clone(),
                cause: Malformed::Unrecognized,
            })
        );
        let uri = format!("bitcoin:?lightning={first}#&lightning={second}");
        assert_eq!(regtest(&uri), Ok(first));
    }

    #[test]
    fn a_key_is_read_with_its_escaped_unreserved_characters_decoded() {
        let first = Invoice::regtest().signed();
        let second = Invoice {
            hash: 2,
            ..Invoice::regtest()
        }
        .signed();
        let uri = format!("bitcoin:?%61mount=0.00001&lightning={first}");
        assert_eq!(
            regtest(&uri),
            Err(ScanError::Inconsistent {
                input: uri.clone(),
                why: WHY_DIFFERED,
            })
        );
        let uri = format!("bitcoin:?%6Cightning={first}&lightning={second}");
        assert_eq!(regtest(&uri), Ok(first.clone()));
        for uri in [
            format!("bitcoin:{ADDRESS}?%72eq-pop=app:&lightning={first}"),
            format!("bitcoin:?req%2Dpop=https:evil&lightning={first}"),
        ] {
            assert_eq!(
                regtest(&uri),
                Err(ScanError::RequiredParameter { input: uri.clone() }),
                "{uri}"
            );
        }
    }

    #[test]
    fn a_key_holding_what_a_uri_query_cannot_is_malformed() {
        /// bitcoin-payment-instructions' reason, `param_key` in `src/lib.rs` at `50562a8`.
        const WHY: &str =
            "A query parameter key in a BIP 321 bitcoin: URI held a character a URI query cannot";
        let first = Invoice::regtest().signed();
        let second = Invoice {
            hash: 2,
            ..Invoice::regtest()
        }
        .signed();
        for uri in [
            format!("bitcoin:?am\nount=0.00001&lightning={first}"),
            format!("bitcoin:?ligh\ttning={second}&lightning={first}"),
            format!("bitcoin:?re\rq-pop=https:evil&lightning={first}"),
            format!("bitcoin:?a mount=0.00001&lightning={first}"),
            format!("bitcoin:?amöunt=0.00001&lightning={first}"),
        ] {
            assert_eq!(
                regtest(&uri),
                Err(ScanError::Malformed {
                    input: uri.clone(),
                    cause: Malformed::Instructions(WHY),
                }),
                "{uri:?}"
            );
        }
    }

    #[test]
    fn a_key_with_a_bad_escape_is_malformed() {
        /// bitcoin-payment-instructions' reason, `param_key` in `src/lib.rs` at `50562a8`.
        const WHY: &str =
            "A query parameter key in a BIP 321 bitcoin: URI was not properly %-encoded";
        let invoice = Invoice::regtest().signed();
        for key in ["%G1", "x%6", "x%"] {
            let uri = format!("bitcoin:?{key}=1&lightning={invoice}");
            assert_eq!(
                regtest(&uri),
                Err(ScanError::Malformed {
                    input: uri.clone(),
                    cause: Malformed::Instructions(WHY),
                }),
                "{uri}"
            );
        }
    }

    #[test]
    fn a_required_label_or_message_refuses_the_uri() {
        let invoice = Invoice::regtest().signed();
        for param in ["req-label=x", "req-message=x", "%72eq-message=x"] {
            let uri = format!("bitcoin:?lightning={invoice}&{param}");
            assert_eq!(
                regtest(&uri),
                Err(ScanError::RequiredParameter { input: uri.clone() }),
                "{uri}"
            );
        }
        let uri = format!("bitcoin:?lightning={invoice}&label=x&message=y");
        assert_eq!(regtest(&uri), Ok(invoice));
    }

    #[test]
    fn a_single_optional_pop_with_a_valid_value_never_refuses() {
        let invoice = Invoice::regtest().signed();
        for pop in [
            "initiatingapp%3a",
            "callbackuri%3abody%3fpop=",
            "app%3a%3f",
            "https%3aiwantyouripaddress.com",
        ] {
            for uri in [
                format!("bitcoin:?lightning={invoice}&pop={pop}"),
                format!("bitcoin:{ADDRESS}?lightning={invoice}&pop={pop}"),
            ] {
                assert_eq!(regtest(&uri), Ok(invoice.clone()), "{uri}");
            }
        }
    }

    #[test]
    fn an_amountless_invoice_beside_an_amount_is_inconsistent() {
        let amountless = Invoice {
            amount_msat: None,
            ..Invoice::regtest()
        }
        .signed();
        for uri in [
            format!("bitcoin:{ADDRESS}?amount=0.001&lightning={amountless}"),
            format!("bitcoin:?amount=0.001&lightning={amountless}"),
        ] {
            assert_eq!(
                regtest(&uri),
                Err(ScanError::Inconsistent {
                    input: uri.clone(),
                    why: WHY_AMOUNTLESS,
                }),
                "{uri}"
            );
        }
    }

    #[test]
    fn an_amount_binds_a_uri_with_no_address() {
        let invoice = Invoice::regtest().signed();
        let uri = format!("bitcoin:?amount=0.00001&lightning={invoice}");
        assert_eq!(
            regtest(&uri),
            Err(ScanError::Inconsistent {
                input: uri.clone(),
                why: WHY_DIFFERED,
            })
        );
    }

    #[test]
    fn an_amount_within_100_sat_of_the_invoice_agrees() {
        for amount_msat in [900_000, 1_100_000] {
            let invoice = Invoice {
                amount_msat: Some(amount_msat),
                ..Invoice::regtest()
            }
            .signed();
            for uri in [
                format!("bitcoin:{ADDRESS}?amount=0.00001&lightning={invoice}"),
                format!("bitcoin:?amount=0.00001&lightning={invoice}"),
            ] {
                assert_eq!(regtest(&uri), Ok(invoice.clone()), "{uri}");
            }
        }
    }

    #[test]
    fn an_amount_past_100_sat_of_the_invoice_disagrees() {
        for amount_msat in [899_999, 1_100_001] {
            let invoice = Invoice {
                amount_msat: Some(amount_msat),
                ..Invoice::regtest()
            }
            .signed();
            for uri in [
                format!("bitcoin:{ADDRESS}?amount=0.00001&lightning={invoice}"),
                format!("bitcoin:?amount=0.00001&lightning={invoice}"),
            ] {
                assert_eq!(
                    regtest(&uri),
                    Err(ScanError::Inconsistent {
                        input: uri.clone(),
                        why: WHY_DIFFERED,
                    }),
                    "{uri}"
                );
            }
        }
    }

    #[test]
    fn an_amount_beside_an_invoice_with_a_fallback_must_equal_its_whole_sats() {
        let invoice = Invoice {
            amount_msat: Some(1_000_001),
            fallback: true,
            ..Invoice::regtest()
        }
        .signed();
        for body in [ADDRESS, ""] {
            let equal = format!("bitcoin:{body}?amount=0.00001001&lightning={invoice}");
            assert_eq!(regtest(&equal), Ok(invoice.clone()), "{equal}");
            let within_100_sat = format!("bitcoin:{body}?amount=0.00001&lightning={invoice}");
            assert_eq!(
                regtest(&within_100_sat),
                Err(ScanError::Inconsistent {
                    input: within_100_sat.clone(),
                    why: WHY_FALLBACKS,
                }),
                "{within_100_sat}"
            );
        }
    }

    #[test]
    fn text_of_no_known_form_is_malformed() {
        for text in ["", "hello", "lnbcrt"] {
            assert_eq!(
                regtest(text),
                Err(ScanError::Malformed {
                    input: text.to_string(),
                    cause: Malformed::Unrecognized,
                })
            );
        }
    }

    #[test]
    fn a_bad_checksum_is_a_malformed_bolt11() {
        let text = format!(
            "lightning:{}",
            broken(&Invoice::regtest().signed().to_string())
        );
        let refused = regtest(&text);
        assert!(
            matches!(
                refused,
                Err(ScanError::Malformed {
                    ref input,
                    cause: Malformed::Bolt11(ParseOrSemanticError::ParseError(Bolt11ParseError::Bech32Error(_))),
                }) if *input == text
            ),
            "{refused:?}"
        );
    }

    #[test]
    fn an_offer_behind_lightning_is_a_malformed_bolt11() {
        let text = format!("lightning:{}", offer(None));
        let refused = regtest(&text);
        assert!(
            matches!(
                refused,
                Err(ScanError::Malformed {
                    ref input,
                    cause: Malformed::Bolt11(ParseOrSemanticError::ParseError(Bolt11ParseError::Bech32Error(_))),
                }) if *input == text
            ),
            "{refused:?}"
        );
    }

    #[test]
    fn an_invoice_currency_is_named_by_its_bolt11_prefix() {
        for (currency, prefix) in [
            (Currency::Bitcoin, "bc"),
            (Currency::BitcoinTestnet, "tb"),
            (Currency::Regtest, "bcrt"),
            (Currency::Signet, "tbs"),
            (Currency::Simnet, "sb"),
        ] {
            assert_eq!(InvoiceCurrency::from(currency.clone()).to_string(), prefix);
            assert_eq!(currency.to_string(), prefix);
        }
        assert_eq!(
            InvoiceCurrency::from(Network::Regtest),
            InvoiceCurrency::Regtest
        );
        assert_eq!(
            InvoiceCurrency::from(Network::Signet),
            InvoiceCurrency::Signet
        );
    }

    #[test]
    fn only_a_broken_parser_contract_is_internal() {
        let internal = ScanError::Parser {
            input: String::new(),
            broke: ParserContract::Pending,
        };
        assert_eq!(internal.kind(), ErrorKind::Internal);
        assert_eq!(
            ScanError::Bolt12 {
                input: String::new()
            }
            .kind(),
            ErrorKind::Rule
        );
    }

    #[test]
    fn payable_from_destination_matches_scan_for_every_destination_variant() {
        let invoice = Invoice::regtest().signed();
        let bolt11_text = invoice.to_string();
        let bolt11 = destination(&bolt11_text, Network::Regtest, NOW).unwrap();
        assert_eq!(
            payable_from_destination(&bolt11_text, bolt11)
                .unwrap()
                .invoice(),
            &invoice
        );

        let addr_text = "alice@example.com";
        let addr = destination(addr_text, Network::Regtest, NOW).unwrap();
        assert_eq!(
            payable_from_destination(addr_text, addr),
            Err(ScanError::UnsupportedMethod {
                input: addr_text.to_string(),
                method: Method::HumanReadableName,
            })
        );

        let lnurl = destination(LNURL, Network::Regtest, NOW).unwrap();
        assert_eq!(
            payable_from_destination(LNURL, lnurl),
            Err(ScanError::UnsupportedMethod {
                input: LNURL.to_string(),
                method: Method::Lnurl,
            })
        );

        let onchain = destination(ADDRESS, Network::Regtest, NOW).unwrap();
        assert_eq!(
            payable_from_destination(ADDRESS, onchain),
            Err(ScanError::OnChainOnly {
                input: ADDRESS.to_string(),
            })
        );
    }

    #[test]
    fn an_invoices_qr_text_is_a_bip_321_uri_with_the_invoice_in_uppercase() {
        let invoice = Invoice::regtest().signed();
        let qr = crate::invoice::receive_qr(&invoice.to_string());
        let bolt11 = qr.strip_prefix("bitcoin:?lightning=").unwrap();
        assert!(bolt11.starts_with("LNBCRT20U1"), "{qr}");
        assert_eq!(bolt11, invoice.to_string().to_ascii_uppercase());
    }

    proptest! {
        #[test]
        fn an_invoices_qr_text_scans_back_to_its_invoice(
            hash in any::<u8>(),
            amount_msat in prop::option::of(1..=u64::MAX / 10),
            fallback in any::<bool>(),
        ) {
            let invoice = Invoice { hash, amount_msat, fallback, ..Invoice::regtest() }.signed();
            prop_assert_eq!(regtest(&crate::invoice::receive_qr(&invoice.to_string())).unwrap(), invoice);
        }

        #[test]
        fn the_schemes_and_keys_case_never_matters(
            scheme_case in prop::collection::vec(any::<bool>(), 9),
            key_case in prop::collection::vec(any::<bool>(), 9),
            upper in any::<bool>(),
            uri in any::<bool>(),
        ) {
            let cased = |word: &str, case: &[bool]| -> String {
                word.chars()
                    .zip(case)
                    .map(|(c, &up)| if up { c.to_ascii_uppercase() } else { c })
                    .collect()
            };
            let invoice = Invoice::regtest().signed();
            let bolt11 = if upper { invoice.to_string().to_uppercase() } else { invoice.to_string() };
            let text = if uri {
                format!("{}:?{}={bolt11}", cased("bitcoin", &scheme_case), cased("lightning", &key_case))
            } else {
                format!("{}:{bolt11}", cased("lightning", &scheme_case))
            };
            prop_assert_eq!(regtest(&text).unwrap(), invoice);
        }
    }
}
