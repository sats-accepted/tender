//! Spec 01, Invoices and sends: reads an LNURL-pay service's answers over HTTP into a checked
//! invoice. Spec 03, A send of everything: sizes a send of everything to such a service.

use std::fmt;
use std::future::Future;
use std::panic::resume_unwind;
use std::sync::Arc;
use std::time::{Duration, SystemTime, SystemTimeError, UNIX_EPOCH};

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use tender_core::amount::Msat;
use tender_core::error::ErrorKind;
use tender_core::fee_limit::MaxRoutingFee;
use tender_core::lnurl::{
    LnurlParamsError, LnurlPayParams, LnurlTarget, LnurlTargetError, LnurlVerifyError,
    OutsideSendable, PayRequest, UrlError, parse_lnurl_target, verify_callback_invoice,
};
use tender_core::network::Network;
use tender_core::scan::Payable;
use tender_core::send::{SendAllError, send_all_amount};
use tokio::runtime::Handle;
use tokio::task::{JoinError, JoinHandle};

use crate::Wallet;
use crate::channels::payment_limit;

/// Longest one call takes, however many requests it makes.
const DEADLINE: Duration = Duration::from_secs(15);
const MAX_BODY: usize = 256 * 1024;
const MAX_HEADERS: usize = 16 * 1024;
const MAX_STATUS_LINE: usize = 1024;
/// The most characters of a service's own reason an error keeps.
const MAX_REASON: usize = 256;

/// A send sized and invoiced, which nothing has paid. To pay it at most once, keep
/// `payable.input()`, and give it to [`Wallet::send`] with `max_fee`, naming no amount.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PreparedLightningSend {
    pub payable: Payable,
    pub amount: Msat,
    pub max_fee: MaxRoutingFee,
    /// Whether the service's maximum cut a send of everything short.
    pub clamped: bool,
    /// The service's `text/plain` description, untrusted text.
    pub description: String,
}

/// An HTTP request that got no whole answer. Its `source` can name the address connected to.
#[derive(Debug, thiserror::Error)]
#[error("the connection or the HTTP exchange failed")]
pub struct LnurlTransportError(#[source] bitreq::Error);

/// What a failure to read an address's `payRequest` adds: the name may be one the wallet cannot
/// pay yet.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NameHint {
    Bip353,
    None,
}

impl fmt::Display for NameHint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Bip353 => {
                "; the name may be a BIP 353 or BOLT 12 one, such as at phoenixwallet.me, which \
                 is not supported yet"
            }
            Self::None => "",
        })
    }
}

/// Why an LNURL-pay service gave no invoice to pay. Nothing was sent.
#[derive(Debug, thiserror::Error)]
pub enum LnurlError {
    #[error(transparent)]
    Amount(OutsideSendable),
    #[error("{host} answered with more than {MAX_BODY} bytes")]
    BodyTooLarge { host: String },
    #[error("reading the clock to check {host}'s invoice")]
    Clock {
        host: String,
        #[source]
        source: SystemTimeError,
    },
    #[error("requesting {host}{hint}")]
    Http {
        host: String,
        hint: NameHint,
        #[source]
        source: LnurlTransportError,
    },
    #[error("{host} answered with HTTP status {status}{hint}")]
    HttpStatus {
        host: String,
        status: i32,
        hint: NameHint,
    },
    #[error("{host}'s answer is not what LNURL-pay has it send")]
    InvalidResponse {
        host: String,
        #[source]
        source: serde_json::Error,
    },
    #[error("{host}'s invoice is refused")]
    Invoice {
        host: String,
        #[source]
        source: Box<LnurlVerifyError>,
    },
    #[error("{host}'s payment request is refused")]
    Params {
        host: String,
        #[source]
        source: LnurlParamsError,
    },
    #[error("{host} answered with a redirect, which the wallet does not follow")]
    RedirectRefused { host: String },
    #[error("{host} refused: {reason:?}")]
    ServiceRefused { host: String, reason: String },
    #[error("asking an LNURL service: the runtime shut down")]
    Shutdown(#[source] JoinError),
    #[error("the LNURL service did not answer within {waited:?}")]
    TimedOut { waited: Duration },
    /// The URL is one the wallet does not request, or `bitreq` reads another in it.
    #[error("the LNURL URL at {host} is not requested")]
    Url {
        host: String,
        #[source]
        source: UrlError,
    },
}

impl LnurlError {
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::Amount(_)
            | Self::BodyTooLarge { .. }
            | Self::InvalidResponse { .. }
            | Self::Invoice { .. }
            | Self::Params { .. }
            | Self::RedirectRefused { .. }
            | Self::Url { .. } => ErrorKind::Rule,
            Self::Clock { .. } => ErrorKind::Internal,
            Self::Http { .. }
            | Self::HttpStatus { .. }
            | Self::ServiceRefused { .. }
            | Self::Shutdown(_)
            | Self::TimedOut { .. } => ErrorKind::Transient,
        }
    }
}

/// Why no send of everything to an LNURL target was prepared. Nothing was sent.
#[derive(Debug, thiserror::Error)]
pub enum LnurlSendError {
    #[error(transparent)]
    Lnurl(#[from] LnurlError),
    #[error("no channel is usable to send over now")]
    NoUsableChannel,
    #[error(transparent)]
    SendAll(#[from] SendAllError),
}

impl LnurlSendError {
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::Lnurl(error) => error.kind(),
            Self::NoUsableChannel => ErrorKind::Transient,
            Self::SendAll(_) => ErrorKind::Rule,
        }
    }
}

/// One answer, whole.
pub(crate) struct HttpAnswer {
    status: i32,
    body: Vec<u8>,
}

/// Why a `GET` got no answer to read.
pub(crate) enum GetError {
    BodyTooLarge,
    Failed(LnurlTransportError),
    Redirect,
    Url(UrlError),
}

/// One `GET`, following no redirect.
pub(crate) trait LnurlHttp: Send + Sync {
    fn get(&self, url: &str) -> impl Future<Output = Result<HttpAnswer, GetError>> + Send;
}

/// The host and port of `url`, for errors.
fn host_of(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    rest.split(['/', '?', '#']).next().unwrap_or(rest)
}

/// Refuses `url` where `bitreq` reads another scheme, host or credentials in it than the core
/// allowed.
fn reread(url: &str, network: Network) -> Result<(), UrlError> {
    let parsed = bitreq::Url::parse(url).map_err(|_| UrlError::Host)?;
    let named = host_of(url);
    let named = named.split_once(':').map_or(named, |(host, _)| host);
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(UrlError::Credentials);
    }
    if parsed.base_url() != named {
        return Err(UrlError::Host);
    }
    let loopback = named == "127.0.0.1" || named.eq_ignore_ascii_case("localhost");
    match parsed.scheme() {
        "http" if loopback && network == Network::Regtest => Ok(()),
        "http" => Err(UrlError::Cleartext),
        "https" => Ok(()),
        _ => Err(UrlError::Scheme),
    }
}

/// [`LnurlHttp`] over `bitreq`, whose future needs a tokio runtime with I/O.
pub(crate) struct Bitreq(pub(crate) Network);

impl LnurlHttp for Bitreq {
    async fn get(&self, url: &str) -> Result<HttpAnswer, GetError> {
        reread(url, self.0).map_err(GetError::Url)?;
        let response = bitreq::get(url)
            .with_max_redirects(0)
            .with_max_body_size(MAX_BODY)
            .with_max_headers_size(MAX_HEADERS)
            .with_max_status_line_length(MAX_STATUS_LINE)
            .send_async()
            .await
            .map_err(|error| match error {
                bitreq::Error::BodyOverflow | bitreq::Error::ErrorBodyOverflow { .. } => {
                    GetError::BodyTooLarge
                }
                // At a limit of no redirects, each of these is a redirect answered.
                bitreq::Error::InfiniteRedirectionLoop
                | bitreq::Error::RedirectLocationMissing
                | bitreq::Error::TooManyRedirections => GetError::Redirect,
                error => GetError::Failed(LnurlTransportError(error)),
            })?;
        // `bitreq` follows no 308, and returns it.
        if (300..400).contains(&response.status_code) {
            return Err(GetError::Redirect);
        }
        Ok(HttpAnswer {
            status: response.status_code,
            body: response.into_bytes(),
        })
    }
}

/// LUD-01's error answer, which any endpoint may give under any status.
#[derive(Deserialize)]
struct Refusal {
    status: String,
    reason: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PayRequestWire {
    tag: String,
    callback: String,
    min_sendable: u64,
    max_sendable: u64,
    metadata: String,
    payer_data: Option<Map<String, Value>>,
}

#[derive(Deserialize)]
struct InvoiceWire {
    pr: String,
}

/// The `T` at `url`. `hint` is added to a failure to reach it, or a 404.
async fn answer<T: DeserializeOwned>(
    http: &impl LnurlHttp,
    url: &str,
    hint: NameHint,
) -> Result<T, LnurlError> {
    let host = host_of(url).to_string();
    let answer = match http.get(url).await {
        Ok(answer) => answer,
        Err(GetError::BodyTooLarge) => return Err(LnurlError::BodyTooLarge { host }),
        Err(GetError::Failed(source)) => return Err(LnurlError::Http { host, hint, source }),
        Err(GetError::Redirect) => return Err(LnurlError::RedirectRefused { host }),
        Err(GetError::Url(source)) => return Err(LnurlError::Url { host, source }),
    };
    // Before the status: LUD-01 has a client read the body whatever the status.
    if let Ok(refusal) = serde_json::from_slice::<Refusal>(&answer.body)
        && refusal.status.eq_ignore_ascii_case("ERROR")
    {
        let reason = refusal
            .reason
            .unwrap_or_default()
            .chars()
            .filter(|c| !c.is_control())
            .take(MAX_REASON)
            .collect();
        return Err(LnurlError::ServiceRefused { host, reason });
    }
    if !(200..300).contains(&answer.status) {
        let status = answer.status;
        let hint = if status == 404 { hint } else { NameHint::None };
        return Err(LnurlError::HttpStatus { host, status, hint });
    }
    serde_json::from_slice(&answer.body)
        .map_err(|source| LnurlError::InvalidResponse { host, source })
}

/// The `text/plain` entry of LUD-06's `metadata`, whose other entries may hold any JSON.
fn description(metadata: &str) -> Result<Option<String>, serde_json::Error> {
    let entries: Vec<Vec<Value>> = serde_json::from_str(metadata)?;
    Ok(entries.iter().find_map(|entry| match entry.as_slice() {
        [Value::String(kind), Value::String(text), ..] if kind == "text/plain" => {
            Some(text.clone())
        }
        _ => None,
    }))
}

async fn resolve(
    http: &impl LnurlHttp,
    target: &LnurlTarget,
    network: Network,
) -> Result<LnurlPayParams, LnurlError> {
    let url = target
        .request_url(network)
        .map_err(|source| LnurlError::Url {
            host: target.to_string(),
            source,
        })?;
    let hint = match target {
        LnurlTarget::Address(_) => NameHint::Bip353,
        LnurlTarget::Url(_) => NameHint::None,
    };
    let wire: PayRequestWire = answer(http, &url, hint).await?;
    let host = host_of(&url).to_string();
    let description =
        description(&wire.metadata).map_err(|source| LnurlError::InvalidResponse {
            host: host.clone(),
            source,
        })?;
    let mandatory_payer_data = wire.payer_data.is_some_and(|fields| {
        fields
            .values()
            .any(|field| field.get("mandatory") == Some(&Value::Bool(true)))
    });
    let request = PayRequest {
        tag: &wire.tag,
        callback: &wire.callback,
        min_sendable: Msat(wire.min_sendable),
        max_sendable: Msat(wire.max_sendable),
        metadata: &wire.metadata,
        description,
        mandatory_payer_data,
    };
    LnurlPayParams::new(request, network).map_err(|source| LnurlError::Params { host, source })
}

/// The invoice of `amount` from `params`' callback, checked.
async fn invoice(
    http: &impl LnurlHttp,
    params: &LnurlPayParams,
    amount: Msat,
    network: Network,
) -> Result<Payable, LnurlError> {
    let url = params.callback_url(amount).map_err(LnurlError::Amount)?;
    let wire: InvoiceWire = answer(http, &url, NameHint::None).await?;
    let host = host_of(&url).to_string();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|source| LnurlError::Clock {
            host: host.clone(),
            source,
        })?;
    verify_callback_invoice(&wire.pr, amount, params.metadata_hash(), network, now).map_err(
        |source| LnurlError::Invoice {
            host,
            source: Box::new(source),
        },
    )
}

async fn prepare(
    http: &impl LnurlHttp,
    params: &LnurlPayParams,
    amount: Msat,
    max_fee: MaxRoutingFee,
    network: Network,
) -> Result<PreparedLightningSend, LnurlError> {
    Ok(PreparedLightningSend {
        payable: invoice(http, params, amount, network).await?,
        amount,
        max_fee,
        clamped: false,
        description: params.description().to_string(),
    })
}

/// `max_fee` is the send's own limit, else the configured one; `limit` reads the most one
/// payment can carry now.
async fn prepare_all(
    http: &impl LnurlHttp,
    target: &LnurlTarget,
    max_fee: Option<MaxRoutingFee>,
    network: Network,
    limit: impl Fn() -> Option<Msat> + Send,
) -> Result<PreparedLightningSend, LnurlSendError> {
    let now = || limit().ok_or(LnurlSendError::NoUsableChannel);
    // Before any request, so a balance the fee limit takes whole tells the service nothing.
    send_all_amount(now()?, max_fee, None)?;
    let params = resolve(http, target, network).await?;
    let bounds = (params.min_sendable(), params.max_sendable());
    // Read again: the balance can have moved while the service answered.
    let plan = send_all_amount(now()?, max_fee, Some(bounds))?;
    Ok(PreparedLightningSend {
        payable: invoice(http, &params, plan.amount, network).await?,
        amount: plan.amount,
        max_fee: plan.max_fee,
        clamped: plan.clamped,
        description: params.description().to_string(),
    })
}

/// Aborts its task when dropped, so a caller that gives up leaves no request running.
struct AbortOnDrop<T>(JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Runs `flow` on `runtime`, which drives its timer and sockets whichever runtime awaits this,
/// for at most `deadline`; `None` past it.
async fn within<T: Send + 'static>(
    runtime: &Handle,
    deadline: Duration,
    flow: impl Future<Output = T> + Send + 'static,
) -> Result<Option<T>, JoinError> {
    let mut task =
        AbortOnDrop(runtime.spawn(async move { tokio::time::timeout(deadline, flow).await.ok() }));
    (&mut task.0)
        .await
        .or_else(|error| match error.try_into_panic() {
            Ok(panic) => resume_unwind(panic),
            Err(error) => Err(error),
        })
}

async fn bounded<T: Send + 'static, E: From<LnurlError> + Send + 'static>(
    runtime: &Handle,
    deadline: Duration,
    flow: impl Future<Output = Result<T, E>> + Send + 'static,
) -> Result<T, E> {
    within(runtime, deadline, flow)
        .await
        .map_err(LnurlError::Shutdown)?
        .ok_or(LnurlError::TimedOut { waited: deadline })?
}

impl Wallet {
    /// Parses `text` (surrounding whitespace trimmed) as an [`LnurlTarget`] valid on the wallet's
    /// network.
    ///
    /// # Errors
    ///
    /// `text` is not a Lightning Address or bech32 LNURL, or its request URL is refused on the
    /// wallet's network.
    pub fn parse_lnurl_target(&self, text: &str) -> Result<LnurlTarget, LnurlTargetError> {
        parse_lnurl_target(text, self.network)
    }

    /// What `target`'s service takes: its range and description. Reads no balance.
    ///
    /// # Errors
    ///
    /// The service cannot be reached within 15 s, redirects, refuses, or answers with something
    /// the wallet cannot pay.
    pub async fn resolve_lnurl(&self, target: &LnurlTarget) -> Result<LnurlPayParams, LnurlError> {
        let (target, network) = (target.clone(), self.network);
        bounded(&self.runtime, DEADLINE, async move {
            resolve(&Bitreq(network), &target, network).await
        })
        .await
    }

    /// An invoice of `amount` from `params`' service, checked, with routing fees to be held to
    /// `max_fee`, else to the configured limit, else to the default for the amount. Sends nothing.
    ///
    /// # Errors
    ///
    /// `amount` is outside the service's range, or as [`Wallet::resolve_lnurl`], or the invoice
    /// is not the one asked for.
    pub async fn prepare_lnurl_send(
        &self,
        params: &LnurlPayParams,
        amount: Msat,
        max_fee: Option<MaxRoutingFee>,
    ) -> Result<PreparedLightningSend, LnurlError> {
        let max_fee = MaxRoutingFee::resolve(max_fee, self.max_routing_fee, amount);
        let (params, network) = (params.clone(), self.network);
        bounded(&self.runtime, DEADLINE, async move {
            prepare(&Bitreq(network), &params, amount, max_fee, network).await
        })
        .await
    }

    /// An invoice from `target`'s service for everything the wallet can send, as
    /// [`tender_core::send::send_all_amount`] sizes it under `max_fee`, else the configured
    /// limit, else the default. Sends nothing. Prepare the next one only once this one's send is
    /// over, as two would size against the same balance.
    ///
    /// # Errors
    ///
    /// No channel is usable, the balance or the service's range leaves nothing to send, or as
    /// [`Wallet::prepare_lnurl_send`].
    pub async fn prepare_lnurl_send_all(
        &self,
        target: &LnurlTarget,
        max_fee: Option<MaxRoutingFee>,
    ) -> Result<PreparedLightningSend, LnurlSendError> {
        let max_fee = max_fee.or(self.max_routing_fee);
        let (target, network) = (target.clone(), self.network);
        let node = Arc::clone(&self.node);
        bounded(&self.runtime, DEADLINE, async move {
            let limit = move || payment_limit(&node.list_channels());
            prepare_all(&Bitreq(network), &target, max_fee, network, limit).await
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use std::sync::Mutex;

    use tender_ldk_engine::bitcoin::hashes::{Hash as _, sha256};
    use tender_ldk_engine::bitcoin::secp256k1::{Secp256k1, SecretKey};
    use tender_ldk_engine::lightning_invoice::{
        Bolt11InvoiceDescription, Currency, InvoiceBuilder, Sha256,
    };
    use tender_ldk_engine::lightning_types::payment::{PaymentHash, PaymentSecret};

    use super::*;

    const METADATA: &str = r#"[["text/identifier",{"any":1}],["text/plain","coffee"]]"#;

    fn invoice_of(amount: u64, hash: Option<[u8; 32]>) -> String {
        let secp = Secp256k1::new();
        let key = SecretKey::from_slice(&[0x42; 32]).unwrap();
        let description = hash.map_or_else(
            || {
                Bolt11InvoiceDescription::Direct(
                    tender_ldk_engine::lightning_invoice::Description::new("coffee".to_string())
                        .unwrap(),
                )
            },
            |hash| Bolt11InvoiceDescription::Hash(Sha256(sha256::Hash::from_byte_array(hash))),
        );
        InvoiceBuilder::new(Currency::Regtest)
            .invoice_description(description)
            .payment_hash(PaymentHash([1; 32]))
            .payment_secret(PaymentSecret([2; 32]))
            .current_timestamp()
            .min_final_cltv_expiry_delta(144)
            .amount_milli_satoshis(amount)
            .build_signed(|digest| secp.sign_ecdsa_recoverable(digest, &key))
            .unwrap()
            .to_string()
    }

    fn pay_request(min: u64, max: u64) -> String {
        serde_json::json!({
            "tag": "payRequest",
            "callback": "https://pay.example/cb",
            "minSendable": min,
            "maxSendable": max,
            "metadata": METADATA,
        })
        .to_string()
    }

    fn pr(invoice: &str) -> String {
        serde_json::json!({"pr": invoice, "routes": []}).to_string()
    }

    /// Answers each `GET` with the next of `answers`, recording its URL.
    struct Mock {
        answers: Mutex<Vec<Result<HttpAnswer, GetError>>>,
        asked: Mutex<Vec<String>>,
    }

    impl Mock {
        fn new(answers: Vec<Result<HttpAnswer, GetError>>) -> Self {
            Self {
                answers: Mutex::new(answers),
                asked: Mutex::new(Vec::new()),
            }
        }

        fn asked(&self) -> Vec<String> {
            self.asked.lock().unwrap().clone()
        }
    }

    impl LnurlHttp for Mock {
        fn get(&self, url: &str) -> impl Future<Output = Result<HttpAnswer, GetError>> + Send {
            self.asked.lock().unwrap().push(url.to_string());
            std::future::ready(self.answers.lock().unwrap().remove(0))
        }
    }

    fn reply(status: i32, body: impl Into<String>) -> HttpAnswer {
        HttpAnswer {
            status,
            body: body.into().into_bytes(),
        }
    }

    fn unreachable_host() -> Result<HttpAnswer, GetError> {
        Err(GetError::Failed(LnurlTransportError(
            bitreq::Error::AddressNotFound,
        )))
    }

    fn address() -> LnurlTarget {
        "shop@pay.example".parse().unwrap()
    }

    fn block_on<T>(future: impl Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    /// Awaits off any runtime with a timer, as a host's own executor would.
    fn without_timer<T>(future: impl Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(future)
    }

    /// A send of everything where the limit is each of `limits` in turn.
    fn all(
        http: &Mock,
        max_fee: Option<u64>,
        limits: &[Option<u64>],
    ) -> Result<PreparedLightningSend, LnurlSendError> {
        let limits = Mutex::new(limits.to_vec());
        let limit = || limits.lock().unwrap().remove(0).map(Msat);
        let max_fee = max_fee.map(|fee| MaxRoutingFee(Msat(fee)));
        block_on(prepare_all(
            http,
            &address(),
            max_fee,
            Network::Regtest,
            limit,
        ))
    }

    #[test]
    fn an_address_is_resolved_then_invoiced_for_the_amount() {
        let asked = invoice_of(5_000, None);
        let http = Mock::new(vec![
            Ok(reply(200, pay_request(1_000, 9_000))),
            Ok(reply(200, pr(&asked))),
        ]);
        block_on(async {
            let params = resolve(&http, &address(), Network::Regtest).await.unwrap();
            assert_eq!(params.description(), "coffee");
            let fee = MaxRoutingFee(Msat(7));
            let prepared = prepare(&http, &params, Msat(5_000), fee, Network::Regtest)
                .await
                .unwrap();
            assert_eq!(prepared.payable.input(), asked);
            assert_eq!(prepared.description, "coffee");
            assert_eq!(
                (prepared.amount, prepared.max_fee, prepared.clamped),
                (Msat(5_000), fee, false)
            );
        });
        assert_eq!(
            http.asked(),
            [
                "https://pay.example/.well-known/lnurlp/shop",
                "https://pay.example/cb?amount=5000",
            ]
        );
    }

    #[test]
    fn an_amount_the_service_does_not_take_asks_for_no_invoice() {
        let http = Mock::new(vec![Ok(reply(200, pay_request(1_000, 9_000)))]);
        block_on(async {
            let params = resolve(&http, &address(), Network::Regtest).await.unwrap();
            let fee = MaxRoutingFee(Msat(7));
            let refused = prepare(&http, &params, Msat(9_001), fee, Network::Regtest).await;
            assert!(matches!(refused, Err(LnurlError::Amount(_))), "{refused:?}");
        });
        assert_eq!(http.asked().len(), 1);
    }

    #[test]
    fn an_invoice_must_name_the_amount_and_commit_to_no_other_metadata() {
        let metadata_hash = sha256::Hash::hash(METADATA.as_bytes()).to_byte_array();
        let fee = MaxRoutingFee(Msat(7));
        let prepared = |invoice: String| {
            let http = Mock::new(vec![
                Ok(reply(200, pay_request(1_000, 9_000))),
                Ok(reply(200, pr(&invoice))),
            ]);
            block_on(async {
                let params = resolve(&http, &address(), Network::Regtest).await.unwrap();
                prepare(&http, &params, Msat(5_000), fee, Network::Regtest).await
            })
        };
        for hash in [None, Some(metadata_hash)] {
            assert!(prepared(invoice_of(5_000, hash)).is_ok(), "{hash:?}");
        }
        assert!(matches!(
            prepared(invoice_of(5_000, Some([7; 32]))),
            Err(LnurlError::Invoice { source, .. })
                if matches!(*source, LnurlVerifyError::DescriptionHash { .. })
        ));
        assert!(matches!(
            prepared(invoice_of(5_001, None)),
            Err(LnurlError::Invoice { source, .. })
                if matches!(*source, LnurlVerifyError::Amount { .. })
        ));
    }

    #[test]
    fn a_services_reason_is_read_whatever_the_status_and_cut_short() {
        let long = "é".repeat(300);
        for status in [200, 400, 404] {
            let body = serde_json::json!({"status": "ERROR", "reason": format!("\u{1b}{long}")});
            let http = Mock::new(vec![Ok(reply(status, body.to_string()))]);
            let refused = block_on(resolve(&http, &address(), Network::Regtest));
            assert!(
                matches!(
                    &refused,
                    Err(LnurlError::ServiceRefused { host, reason })
                        if host == "pay.example" && *reason == "é".repeat(256)
                ),
                "{status}: {refused:?}"
            );
        }
    }

    #[test]
    fn an_address_that_cannot_be_reached_or_is_not_found_hints_at_bip_353() {
        for answer in [unreachable_host(), Ok(reply(404, "<html>"))] {
            let http = Mock::new(vec![answer]);
            let refused = block_on(resolve(&http, &address(), Network::Regtest)).unwrap_err();
            assert!(refused.to_string().contains("BIP 353"), "{refused}");
        }
        let http = Mock::new(vec![Ok(reply(500, "<html>"))]);
        let refused = block_on(resolve(&http, &address(), Network::Regtest));
        assert!(
            matches!(
                refused,
                Err(LnurlError::HttpStatus {
                    status: 500,
                    hint: NameHint::None,
                    ..
                })
            ),
            "{refused:?}"
        );
    }

    #[test]
    fn a_mandatory_payer_field_is_refused() {
        let mut body: Value = serde_json::from_str(&pay_request(1, 2)).unwrap();
        body["payerData"] = serde_json::json!({"name": {"mandatory": true}});
        let http = Mock::new(vec![Ok(reply(200, body.to_string()))]);
        let refused = block_on(resolve(&http, &address(), Network::Regtest));
        assert!(
            matches!(
                refused,
                Err(LnurlError::Params {
                    source: LnurlParamsError::MandatoryPayerData,
                    ..
                })
            ),
            "{refused:?}"
        );
    }

    #[test]
    fn everything_the_fee_limit_takes_whole_asks_the_service_nothing() {
        let http = Mock::new(Vec::new());
        assert!(matches!(
            all(&http, None, &[Some(50_000)]),
            Err(LnurlSendError::SendAll(
                SendAllError::InsufficientForFee { .. }
            ))
        ));
        assert!(matches!(
            all(&http, None, &[None]),
            Err(LnurlSendError::NoUsableChannel)
        ));
        assert_eq!(http.asked(), Vec::<String>::new());
    }

    #[test]
    fn a_channel_gone_while_the_service_answered_asks_for_no_invoice() {
        let http = Mock::new(vec![Ok(reply(200, pay_request(1_000, 9_000)))]);
        assert!(matches!(
            all(&http, None, &[Some(1_000_000), None]),
            Err(LnurlSendError::NoUsableChannel)
        ));
        assert_eq!(http.asked().len(), 1);
    }

    #[test]
    fn everything_is_sized_by_the_balance_read_after_the_service_answered() {
        // A configured limit under the default 50 sat and 1% holds back only itself.
        let invoice = invoice_of(90_000, None);
        let http = Mock::new(vec![
            Ok(reply(200, pay_request(1_000, 900_000))),
            Ok(reply(200, pr(&invoice))),
        ]);
        let prepared = all(&http, Some(10_000), &[Some(1_000_000), Some(100_000)]).unwrap();
        assert_eq!(
            (prepared.amount, prepared.max_fee, prepared.clamped),
            (Msat(90_000), MaxRoutingFee(Msat(10_000)), false)
        );
        assert_eq!(http.asked()[1], "https://pay.example/cb?amount=90000");
    }

    #[test]
    fn everything_over_the_services_maximum_is_clamped_to_it() {
        let invoice = invoice_of(9_000, None);
        let http = Mock::new(vec![
            Ok(reply(200, pay_request(1_000, 9_999))),
            Ok(reply(200, pr(&invoice))),
        ]);
        let prepared = all(&http, None, &[Some(1_000_000), Some(1_000_000)]).unwrap();
        assert_eq!((prepared.amount, prepared.clamped), (Msat(9_000), true));
    }

    #[test]
    fn a_flow_past_its_deadline_is_timed_out() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let deadline = Duration::from_millis(10);
        let waited = without_timer(bounded::<(), LnurlError>(
            runtime.handle(),
            deadline,
            std::future::pending(),
        ));
        assert!(
            matches!(waited, Err(LnurlError::TimedOut { waited }) if waited == deadline),
            "{waited:?}"
        );
    }

    #[test]
    fn a_caller_that_gives_up_aborts_the_flow() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let held = Arc::new(());
        let inside = Arc::clone(&held);
        without_timer(async {
            let mut flow = std::pin::pin!(within(runtime.handle(), DEADLINE, async move {
                std::future::pending::<()>().await;
                drop(inside);
            }));
            let mut context = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(flow.as_mut().poll(&mut context).is_pending());
        });
        let started = std::time::Instant::now();
        while Arc::strong_count(&held) > 1 {
            assert!(started.elapsed() < Duration::from_secs(5), "still running");
            std::thread::yield_now();
        }
    }

    /// Serves `response` to one connection; the URL to ask.
    fn serve(response: Vec<u8>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/pay", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.read(&mut [0; 4096]);
            // The client hangs up early on an answer over its limits.
            let _ = stream.write_all(&response);
        });
        url
    }

    fn response(head: &str, body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 {head}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    fn fetch(response: Vec<u8>) -> Result<Value, LnurlError> {
        let url = serve(response);
        block_on(answer(&Bitreq(Network::Regtest), &url, NameHint::None))
    }

    #[test]
    fn no_redirect_is_followed() {
        for head in [
            "301 Moved\r\nLocation: http://127.0.0.1:1/x",
            "302 Found\r\nLocation: /x",
            "302 Found\r\nLocation: /pay",
            "303 See Other\r\nLocation: https://example.com/",
            "307 Temporary\r\nLocation: /x",
            "308 Permanent\r\nLocation: /x",
            "302 Found",
        ] {
            let refused = fetch(response(head, ""));
            assert!(
                matches!(refused, Err(LnurlError::RedirectRefused { .. })),
                "{head}: {refused:?}"
            );
        }
    }

    #[test]
    fn a_body_over_256_kib_is_refused() {
        let refused = fetch(response("200 OK", &"a".repeat(MAX_BODY + 1)));
        assert!(
            matches!(refused, Err(LnurlError::BodyTooLarge { .. })),
            "{refused:?}"
        );
    }

    #[test]
    fn a_reason_under_an_error_status_is_read_off_the_wire() {
        for head in ["400 Bad Request", "404 Not Found"] {
            let refused = fetch(response(head, r#"{"status":"ERROR","reason":"closed"}"#));
            assert!(
                matches!(&refused, Err(LnurlError::ServiceRefused { reason, .. }) if reason == "closed"),
                "{head}: {refused:?}"
            );
        }
    }

    #[test]
    fn a_url_bitreq_would_read_differently_is_not_requested() {
        for (url, why) in [
            ("http://example.com/", UrlError::Cleartext),
            ("https://a@example.com/", UrlError::Credentials),
            ("ftp://example.com/", UrlError::Scheme),
        ] {
            assert_eq!(reread(url, Network::Regtest), Err(why), "{url}");
        }
        assert_eq!(
            reread("https://example.com:8443/a?b=1", Network::Signet),
            Ok(())
        );
    }

    #[test]
    fn cleartext_loopback_is_requested_on_regtest_only() {
        for url in ["http://127.0.0.1:1/x", "http://LocalHost/x"] {
            assert_eq!(reread(url, Network::Regtest), Ok(()), "{url}");
            assert_eq!(
                reread(url, Network::Signet),
                Err(UrlError::Cleartext),
                "{url}"
            );
        }
    }
}
