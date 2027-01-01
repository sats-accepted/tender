//! Spec 01, The web bridge: which requests the bridge admits, checked in order with the first
//! failure answering, and which answers it signs, under which key.

use std::fmt;
use std::num::ParseIntError;
use std::str::FromStr;
use std::time::Instant;

use http::header::{AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, HOST, ORIGIN, TRANSFER_ENCODING};
use http::request::Parts;
use http::{HeaderMap, HeaderName, Method, StatusCode, Version};
use serde::Deserialize;

use crate::credential::{Credentials, Found, LinkId, ResponseKey, SessionNumber, Ticket, Token};
use crate::hex;
use crate::mac::Nonce;

/// The header a request's nonce is in.
pub const NONCE: HeaderName = HeaderName::from_static("tender-nonce");
/// The header a signed answer's MAC is in.
pub const MAC: HeaderName = HeaderName::from_static("tender-mac");
/// The largest body a request may have, in bytes.
pub const MAX_BODY: usize = 64 * 1024;

const SEC_FETCH_MODE: HeaderName = HeaderName::from_static("sec-fetch-mode");
const SEC_FETCH_SITE: HeaderName = HeaderName::from_static("sec-fetch-site");

/// The port `tender web` is asked to listen on: 0 lets the system pick, and 80 is refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Port(u16);

impl Port {
    pub fn get(self) -> u16 {
        self.0
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PortError {
    /// A browser leaves the default port out of `Host` and `Origin` (spec 01, External evidence).
    #[error(
        "port 80 is refused: a browser leaves it out of Host and Origin, which tender web checks"
    )]
    Default,
    #[error("{input:?} is not a port")]
    NotAPort {
        input: String,
        #[source]
        source: ParseIntError,
    },
    #[error("tender web is not listening on a port")]
    Unbound,
}

impl FromStr for Port {
    type Err = PortError;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        match input.parse::<u16>() {
            Err(source) => Err(PortError::NotAPort {
                input: input.to_string(),
                source,
            }),
            Ok(80) => Err(PortError::Default),
            Ok(port) => Ok(Self(port)),
        }
    }
}

/// One of the page's files.
#[derive(Debug)]
pub struct Asset {
    pub path: &'static str,
    pub content_type: &'static str,
    pub body: &'static [u8],
}

#[derive(Clone, Debug)]
pub struct Config {
    host: String,
    origin: String,
    allow_send: bool,
    assets: &'static [Asset],
}

impl Config {
    /// The config of a bridge listening on `port`, serving the files at `assets`, with the
    /// routes of a send only if `allow_send`.
    ///
    /// # Errors
    ///
    /// `port` is 0, which no listener is bound to, or 80.
    pub fn new(port: u16, allow_send: bool, assets: &'static [Asset]) -> Result<Self, PortError> {
        match port {
            0 => Err(PortError::Unbound),
            80 => Err(PortError::Default),
            port => Ok(Self {
                host: format!("127.0.0.1:{port}"),
                origin: format!("http://127.0.0.1:{port}"),
                allow_send,
                assets,
            }),
        }
    }

    pub(crate) fn origin(&self) -> &str {
        &self.origin
    }

    pub(crate) fn allow_send(&self) -> bool {
        self.allow_send
    }
}

/// A payment hash a path names.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PaymentHash([u8; 32]);

impl fmt::Display for PaymentHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex::encode(&self.0))
    }
}

/// The id of a channel a path names.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ChannelId([u8; 32]);

impl fmt::Display for ChannelId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex::encode(&self.0))
    }
}

/// The id of an on-chain send a path names.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OnchainSendId([u8; 32]);

impl fmt::Display for OnchainSendId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex::encode(&self.0))
    }
}

/// A daemon route the bridge forwards to; the event stream is [`Admission::Stream`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Route {
    /// A page of the feed, after the daemon's cursor if it has one.
    Activity(Option<String>),
    Balance,
    BumpOnchainPayment(OnchainSendId),
    Channels,
    CloseChannel(ChannelId),
    EstimateRoutingFee,
    Invoice(PaymentHash),
    NewAddress,
    NewInvoice,
    NewLnurlInvoice,
    NewOnchainPayment,
    NewPayment,
    Node,
    OnchainFeeEstimates,
    OnchainPayment(OnchainSendId),
    Payment(PaymentHash),
    PreflightOnchainPayment,
    PreflightOnchainTiers,
    PreflightSend,
}

impl Route {
    pub fn method(&self) -> Method {
        match self {
            Self::Activity(_)
            | Self::Balance
            | Self::Channels
            | Self::Invoice(_)
            | Self::Node
            | Self::OnchainFeeEstimates
            | Self::OnchainPayment(_)
            | Self::Payment(_) => Method::GET,
            Self::BumpOnchainPayment(_)
            | Self::CloseChannel(_)
            | Self::EstimateRoutingFee
            | Self::NewAddress
            | Self::NewInvoice
            | Self::NewLnurlInvoice
            | Self::NewOnchainPayment
            | Self::NewPayment
            | Self::PreflightOnchainPayment
            | Self::PreflightOnchainTiers
            | Self::PreflightSend => Method::POST,
        }
    }

    /// The daemon's path, which is the bridge's without `/api`.
    pub fn daemon_path(&self) -> String {
        match self {
            Self::Activity(None) => "/activity".to_string(),
            Self::Activity(Some(cursor)) => format!("/activity?cursor={cursor}"),
            Self::Balance => "/balance".to_string(),
            Self::BumpOnchainPayment(id) => format!("/onchain-payments/{id}/bump"),
            Self::Channels => "/channels".to_string(),
            Self::CloseChannel(id) => format!("/channels/{id}/close"),
            Self::EstimateRoutingFee => "/payments/estimate-fee".to_string(),
            Self::Invoice(hash) => format!("/invoices/{hash}"),
            Self::NewAddress => "/addresses".to_string(),
            Self::NewInvoice => "/invoices".to_string(),
            Self::NewLnurlInvoice => "/lnurl-invoices".to_string(),
            Self::NewOnchainPayment => "/onchain-payments".to_string(),
            Self::NewPayment => "/payments".to_string(),
            Self::Node => "/node".to_string(),
            Self::OnchainFeeEstimates => "/onchain-fee-estimates".to_string(),
            Self::OnchainPayment(id) => format!("/onchain-payments/{id}"),
            Self::Payment(hash) => format!("/payments/{hash}"),
            Self::PreflightOnchainPayment => "/onchain-payments/preflight".to_string(),
            Self::PreflightOnchainTiers => "/onchain-payments/preflight-tiers".to_string(),
            Self::PreflightSend => "/payments/preflight".to_string(),
        }
    }

    /// Whether the bridge forwards the request's body and its `Content-Type`.
    pub fn takes_body(&self) -> bool {
        matches!(
            self,
            Self::BumpOnchainPayment(_)
                | Self::CloseChannel(_)
                | Self::EstimateRoutingFee
                | Self::NewInvoice
                | Self::NewLnurlInvoice
                | Self::NewOnchainPayment
                | Self::NewPayment
                | Self::PreflightOnchainPayment
                | Self::PreflightOnchainTiers
                | Self::PreflightSend
        )
    }
}

/// The key and nonce an answer is signed with.
#[derive(Clone, Debug)]
pub struct Signing {
    pub key: ResponseKey,
    pub nonce: Nonce,
}

#[derive(Debug)]
pub enum Admission {
    /// `POST /session`: the shell reads the body with [`exchange_id`] and exchanges the link.
    Exchange {
        nonce: Nonce,
    },
    Forward {
        route: Route,
        signing: Signing,
    },
    /// Signed when the request's session was found and its nonce read.
    Refuse {
        refusal: Refusal,
        signing: Option<Signing>,
    },
    Serve(&'static Asset),
    /// The stream of `session`, whose ticket admission spent. `session` may close before the
    /// shell registers the stream, so the shell checks [`Credentials::is_open`] after it does.
    Stream {
        session: SessionNumber,
    },
    /// `POST /api/events/ticket` from `session`, which the shell issues a ticket under the same
    /// borrow of the credentials, answered `200` and signed.
    Ticket {
        session: SessionNumber,
        signing: Signing,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Refusal {
    /// The nonce is missing, repeated or not 32 lowercase hex digits.
    BadNonce,
    /// A path parameter is not 64 lowercase hex digits.
    BadPath,
    /// Not HTTP/1.1, or a target that is not a path.
    BadRequestLine,
    /// An exchange whose body is not `{"id"}` with 64 lowercase hex digits.
    BadSession,
    CrossSite,
    /// An exchange presenting a code the run does not hold.
    LinkUnknown,
    /// An exchange presenting a code already used.
    LinkUsed,
    /// The path is served, but not for this method.
    MethodNotAllowed {
        allow: &'static str,
    },
    /// A method other than `GET` or `HEAD` without `Origin`.
    NoOrigin,
    NotFound,
    NotJson,
    /// `OPTIONS`, so no preflight passes.
    Preflight {
        allow: &'static str,
    },
    TooLarge,
    /// No live credential: missing, wrong, repeated or spent.
    Unauthorized,
    /// A body on a route that takes none.
    UnexpectedBody,
    WrongHost,
    WrongOrigin,
}

impl Refusal {
    pub fn status(self) -> StatusCode {
        match self {
            Self::BadNonce
            | Self::BadPath
            | Self::BadRequestLine
            | Self::BadSession
            | Self::UnexpectedBody => StatusCode::BAD_REQUEST,
            Self::CrossSite | Self::NoOrigin | Self::WrongHost | Self::WrongOrigin => {
                StatusCode::FORBIDDEN
            }
            Self::LinkUnknown | Self::LinkUsed | Self::Unauthorized => StatusCode::UNAUTHORIZED,
            Self::MethodNotAllowed { .. } | Self::Preflight { .. } => {
                StatusCode::METHOD_NOT_ALLOWED
            }
            Self::NotFound => StatusCode::NOT_FOUND,
            Self::NotJson => StatusCode::UNSUPPORTED_MEDIA_TYPE,
            Self::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
        }
    }

    /// Its RFC 9457 `type` URI.
    pub fn problem_type(self) -> &'static str {
        match self {
            Self::BadNonce => "/problems/web-bad-nonce",
            Self::BadPath => "/problems/web-bad-path",
            Self::BadRequestLine => "/problems/web-bad-request-line",
            Self::BadSession => "/problems/web-bad-session",
            Self::CrossSite => "/problems/web-cross-site",
            Self::LinkUnknown => "/problems/web-link-unknown",
            Self::LinkUsed => "/problems/web-link-used",
            Self::MethodNotAllowed { .. } => "/problems/web-method-not-allowed",
            Self::NoOrigin => "/problems/web-no-origin",
            Self::NotFound => "/problems/web-not-found",
            Self::NotJson => "/problems/web-not-json",
            Self::Preflight { .. } => "/problems/web-preflight",
            Self::TooLarge => "/problems/web-too-large",
            Self::Unauthorized => "/problems/web-unauthorized",
            Self::UnexpectedBody => "/problems/web-unexpected-body",
            Self::WrongHost => "/problems/web-wrong-host",
            Self::WrongOrigin => "/problems/web-wrong-origin",
        }
    }

    /// Its RFC 9457 `title`.
    pub fn title(self) -> &'static str {
        match self {
            Self::BadNonce => "Bad nonce",
            Self::BadPath => "Bad path parameter",
            Self::BadRequestLine => "Bad request line",
            Self::BadSession => "Bad session request",
            Self::CrossSite => "Cross-site request",
            Self::LinkUnknown => "Code not live",
            Self::LinkUsed => "Code already used",
            Self::MethodNotAllowed { .. } => "Method not allowed",
            Self::NoOrigin => "No origin",
            Self::NotFound => "Not found",
            Self::NotJson => "Not JSON",
            Self::Preflight { .. } => "Preflight refused",
            Self::TooLarge => "Body too large",
            Self::Unauthorized => "No live credential",
            Self::UnexpectedBody => "Unexpected body",
            Self::WrongHost => "Wrong host",
            Self::WrongOrigin => "Wrong origin",
        }
    }

    /// Its RFC 9457 `detail`: what would let the request through.
    pub fn detail(self) -> &'static str {
        match self {
            Self::BadNonce => "Send one Tender-Nonce of 32 lowercase hex digits.",
            Self::BadPath => "A path identifier must be 64 lowercase hex digits.",
            Self::BadRequestLine => "Send HTTP/1.1 with a path as the target.",
            Self::BadSession => "Post {\"id\"} with the link's id in 64 lowercase hex digits.",
            Self::CrossSite | Self::WrongOrigin => {
                "Only the page the bridge serves may send this request."
            }
            Self::LinkUnknown => {
                "The code was never printed or has expired; press Enter in tender web for a new one."
            }
            Self::LinkUsed => {
                "The code was used already, and its session is closed; press Enter in tender web \
                 for a new one."
            }
            Self::MethodNotAllowed { .. } => "The path takes only the methods in Allow.",
            Self::NoOrigin => "A request other than GET or HEAD carries Origin.",
            Self::NotFound => "The bridge serves no such path or query.",
            Self::NotJson => "Send the body as application/json.",
            Self::Preflight { .. } => "The bridge answers no request of another origin.",
            Self::TooLarge => "A request body is at most 64 KiB.",
            Self::Unauthorized => "Enter a code tender web printed to open a session.",
            Self::UnexpectedBody => "The route takes no body.",
            Self::WrongHost => "Address the bridge as 127.0.0.1 with its port.",
        }
    }

    /// The `Allow` a `405` carries, which RFC 9110 §15.5.6 requires.
    pub fn allow(self) -> Option<&'static str> {
        match self {
            Self::MethodNotAllowed { allow } | Self::Preflight { allow } => Some(allow),
            _ => None,
        }
    }

    /// The `WWW-Authenticate` a `401` carries, which RFC 9110 §15.5.2 requires; RFC 6750 §3
    /// requires an auth-param after `Bearer`.
    pub fn challenge(self) -> Option<&'static str> {
        (self.status() == StatusCode::UNAUTHORIZED).then_some(r#"Bearer realm="tender-web""#)
    }
}

#[derive(Clone, Copy, Debug)]
enum Resource<'a> {
    Activity,
    Addresses,
    Asset(&'static Asset),
    Balance,
    BumpOnchainPayment(&'a str),
    Channels,
    CloseChannel(&'a str),
    EstimateRoutingFee,
    Events,
    Invoice(&'a str),
    Invoices,
    LnurlInvoices,
    Node,
    OnchainFeeEstimates,
    OnchainPayment(&'a str),
    OnchainPayments,
    Payment(&'a str),
    Payments,
    PreflightOnchainPayment,
    PreflightOnchainTiers,
    PreflightSend,
    Session,
    Ticket,
}

impl<'a> Resource<'a> {
    /// What `path` names; the bridge's routes before the page's files. Without `allow_send` the
    /// routes of a send name nothing.
    fn of(path: &'a str, allow_send: bool, assets: &'static [Asset]) -> Option<Self> {
        match path {
            "/api/activity" => Some(Self::Activity),
            "/api/addresses" => Some(Self::Addresses),
            "/api/balance" => Some(Self::Balance),
            "/api/channels" => Some(Self::Channels),
            "/api/events" => Some(Self::Events),
            "/api/events/ticket" => Some(Self::Ticket),
            "/api/invoices" => Some(Self::Invoices),
            "/api/lnurl-invoices" => allow_send.then_some(Self::LnurlInvoices),
            "/api/node" => Some(Self::Node),
            "/api/onchain-fee-estimates" => allow_send.then_some(Self::OnchainFeeEstimates),
            "/api/onchain-payments" => allow_send.then_some(Self::OnchainPayments),
            // Not left to the `/api/onchain-payments/` segment below, which would read it as an id.
            "/api/onchain-payments/preflight" => {
                allow_send.then_some(Self::PreflightOnchainPayment)
            }
            "/api/onchain-payments/preflight-tiers" => {
                allow_send.then_some(Self::PreflightOnchainTiers)
            }
            // Not left to the `/api/payments/` segment below, which would answer them 405 or 400.
            "/api/payments" => allow_send.then_some(Self::Payments),
            "/api/payments/estimate-fee" => allow_send.then_some(Self::EstimateRoutingFee),
            "/api/payments/preflight" => allow_send.then_some(Self::PreflightSend),
            "/session" => Some(Self::Session),
            _ => {
                let segment = |prefix| {
                    path.strip_prefix(prefix)
                        .filter(|rest: &&str| !rest.is_empty() && !rest.contains('/'))
                };
                let bumped = path
                    .strip_prefix("/api/onchain-payments/")
                    .and_then(|rest| rest.strip_suffix("/bump"))
                    .filter(|id| !id.is_empty() && !id.contains('/'));
                let closed = path
                    .strip_prefix("/api/channels/")
                    .and_then(|rest| rest.strip_suffix("/close"))
                    .filter(|id| !id.is_empty() && !id.contains('/'));
                if let Some(id) = closed {
                    return allow_send.then_some(Self::CloseChannel(id));
                }
                if let Some(id) = bumped {
                    return allow_send.then_some(Self::BumpOnchainPayment(id));
                }
                segment("/api/invoices/")
                    .map(Self::Invoice)
                    .or_else(|| segment("/api/onchain-payments/").map(Self::OnchainPayment))
                    .or_else(|| segment("/api/payments/").map(Self::Payment))
                    .or_else(|| {
                        assets
                            .iter()
                            .find(|asset| asset.path == path)
                            .map(Self::Asset)
                    })
            }
        }
    }

    fn allow(self) -> &'static str {
        match self {
            Self::Activity
            | Self::Balance
            | Self::Channels
            | Self::Events
            | Self::Invoice(_)
            | Self::Node
            | Self::OnchainFeeEstimates
            | Self::OnchainPayment(_)
            | Self::Payment(_) => "GET",
            Self::Addresses
            | Self::BumpOnchainPayment(_)
            | Self::CloseChannel(_)
            | Self::EstimateRoutingFee
            | Self::Invoices
            | Self::LnurlInvoices
            | Self::OnchainPayments
            | Self::Payments
            | Self::PreflightOnchainPayment
            | Self::PreflightOnchainTiers
            | Self::PreflightSend
            | Self::Session
            | Self::Ticket => "POST",
            Self::Asset(_) => "GET, HEAD",
        }
    }

    fn takes(self, method: &Method) -> bool {
        match self {
            Self::Activity
            | Self::Balance
            | Self::Channels
            | Self::Events
            | Self::Invoice(_)
            | Self::Node
            | Self::OnchainFeeEstimates
            | Self::OnchainPayment(_)
            | Self::Payment(_) => method == Method::GET,
            Self::Addresses
            | Self::BumpOnchainPayment(_)
            | Self::CloseChannel(_)
            | Self::EstimateRoutingFee
            | Self::Invoices
            | Self::LnurlInvoices
            | Self::OnchainPayments
            | Self::Payments
            | Self::PreflightOnchainPayment
            | Self::PreflightOnchainTiers
            | Self::PreflightSend
            | Self::Session
            | Self::Ticket => method == Method::POST,
            Self::Asset(_) => method == Method::GET || method == Method::HEAD,
        }
    }

    /// Whether it takes a body, which is JSON.
    fn body(self) -> bool {
        matches!(
            self,
            Self::BumpOnchainPayment(_)
                | Self::CloseChannel(_)
                | Self::EstimateRoutingFee
                | Self::Invoices
                | Self::LnurlInvoices
                | Self::OnchainPayments
                | Self::Payments
                | Self::PreflightOnchainPayment
                | Self::PreflightOnchainTiers
                | Self::PreflightSend
                | Self::Session
        )
    }

    /// Whether it needs a session's bearer token.
    fn bearer(self) -> bool {
        !matches!(self, Self::Asset(_) | Self::Events | Self::Session)
    }

    /// Whether its requests carry a nonce.
    fn nonce(self) -> bool {
        !matches!(self, Self::Asset(_) | Self::Events)
    }
}

/// The value of `name`, when it appears at most once.
fn at_most_one<'a>(headers: &'a HeaderMap, name: &HeaderName) -> Result<Option<&'a [u8]>, ()> {
    let mut values = headers.get_all(name).iter();
    match (values.next(), values.next()) {
        (None, _) => Ok(None),
        (Some(value), None) => Ok(Some(value.as_bytes())),
        (Some(_), Some(_)) => Err(()),
    }
}

/// The token of an `Authorization: Bearer` value; the scheme is case-insensitive (RFC 9110
/// §11.1).
fn bearer(value: &[u8]) -> Option<Token> {
    let (scheme, token) = value.split_at_checked(7)?;
    scheme
        .eq_ignore_ascii_case(b"bearer ")
        .then(|| Token::from_hex(token))
        .flatten()
}

/// What passed admission, before a ticket is spent or issued.
enum Admitted {
    Asset(&'static Asset),
    Exchange(Nonce),
    Forward(Route, Signing),
    Stream(usize),
    Ticket(SessionNumber, Signing),
}

type Refused = (Refusal, Option<Signing>);

fn unsigned(refusal: Refusal) -> Refused {
    (refusal, None)
}

/// The checks of spec 01's refusal list, in order.
#[expect(
    clippy::too_many_lines,
    reason = "one function keeps the checks visibly in their order"
)]
fn check(head: &Parts, credentials: &Credentials, config: &Config) -> Result<Admitted, Refused> {
    let headers = &head.headers;
    let uri = &head.uri;
    let path = uri.path();

    if head.version != Version::HTTP_11
        || uri.scheme().is_some()
        || uri.authority().is_some()
        || !path.starts_with('/')
    {
        return Err(unsigned(Refusal::BadRequestLine));
    }

    if at_most_one(headers, &HOST) != Ok(Some(config.host.as_bytes())) {
        return Err(unsigned(Refusal::WrongHost));
    }

    let origin = at_most_one(headers, &ORIGIN).map_err(|()| unsigned(Refusal::WrongOrigin))?;
    if origin.is_some_and(|origin| origin != config.origin.as_bytes()) {
        return Err(unsigned(Refusal::WrongOrigin));
    }

    let method = &head.method;
    if method != Method::GET && method != Method::HEAD && origin.is_none() {
        return Err(unsigned(Refusal::NoOrigin));
    }

    let site = at_most_one(headers, &SEC_FETCH_SITE).map_err(|()| unsigned(Refusal::CrossSite))?;
    let navigation = method == Method::GET
        && path == "/"
        && matches!(at_most_one(headers, &SEC_FETCH_MODE), Ok(Some(b"navigate")));
    match site {
        None | Some(b"same-origin") => {}
        Some(b"none") if navigation => {}
        Some(_) => return Err(unsigned(Refusal::CrossSite)),
    }

    let resource = Resource::of(path, config.allow_send, config.assets);
    if method == Method::OPTIONS {
        return Err(unsigned(Refusal::Preflight {
            allow: resource.map_or("", Resource::allow),
        }));
    }

    let resource = resource.ok_or(unsigned(Refusal::NotFound))?;
    if !resource.takes(method) {
        return Err(unsigned(Refusal::MethodNotAllowed {
            allow: resource.allow(),
        }));
    }
    let parameter = match (resource, uri.query()) {
        (Resource::Activity, Some(query)) => Some(
            query
                .strip_prefix("cursor=")
                .filter(|cursor| !cursor.is_empty() && !cursor.contains('&'))
                .ok_or(unsigned(Refusal::NotFound))?,
        ),
        (Resource::Events, Some(query)) => Some(
            query
                .strip_prefix("ticket=")
                .filter(|ticket| !ticket.contains('&'))
                .ok_or(unsigned(Refusal::NotFound))?,
        ),
        (_, Some(_)) => return Err(unsigned(Refusal::NotFound)),
        (_, None) => None,
    };

    let found: Option<Found> = if resource.bearer() {
        let token = at_most_one(headers, &AUTHORIZATION)
            .ok()
            .flatten()
            .and_then(bearer)
            .ok_or(unsigned(Refusal::Unauthorized))?;
        Some(
            credentials
                .session(&token)
                .ok_or(unsigned(Refusal::Unauthorized))?,
        )
    } else {
        None
    };
    let ticket = match resource {
        Resource::Events => Some(
            parameter
                .and_then(|ticket| Ticket::from_hex(ticket.as_bytes()))
                .and_then(|ticket| credentials.ticket_index(&ticket))
                .ok_or(unsigned(Refusal::Unauthorized))?,
        ),
        _ => None,
    };

    let nonce = if resource.nonce() {
        Some(
            at_most_one(headers, &NONCE)
                .ok()
                .flatten()
                .and_then(Nonce::from_hex)
                .ok_or(unsigned(Refusal::BadNonce))?,
        )
    } else {
        None
    };
    let session = found.as_ref().map(|found| found.session);
    let signing = found.zip(nonce).map(|(found, nonce)| Signing {
        key: found.key,
        nonce,
    });
    let refuse = |refusal| (refusal, signing.clone());

    let length = at_most_one(headers, &CONTENT_LENGTH);
    if resource.body() {
        if !matches!(
            at_most_one(headers, &CONTENT_TYPE),
            Ok(Some(b"application/json"))
        ) {
            return Err(refuse(Refusal::NotJson));
        }
    } else if headers.contains_key(TRANSFER_ENCODING) || !matches!(length, Ok(None | Some(b"0"))) {
        return Err(refuse(Refusal::UnexpectedBody));
    }

    let length = length.map_err(|()| refuse(Refusal::TooLarge))?;
    if length.is_some_and(|length| {
        !length.iter().all(u8::is_ascii_digit)
            || std::str::from_utf8(length)
                .ok()
                .and_then(|length| length.parse::<usize>().ok())
                .is_none_or(|length| length > MAX_BODY)
    }) {
        return Err(refuse(Refusal::TooLarge));
    }

    let hex32 =
        |segment: &str| hex::decode(segment.as_bytes()).ok_or_else(|| refuse(Refusal::BadPath));
    let route = match resource {
        Resource::Activity => Route::Activity(parameter.map(str::to_owned)),
        Resource::Addresses => Route::NewAddress,
        Resource::Asset(asset) => return Ok(Admitted::Asset(asset)),
        Resource::Balance => Route::Balance,
        Resource::BumpOnchainPayment(segment) => {
            Route::BumpOnchainPayment(OnchainSendId(hex32(segment)?))
        }
        Resource::Channels => Route::Channels,
        Resource::CloseChannel(segment) => Route::CloseChannel(ChannelId(hex32(segment)?)),
        Resource::EstimateRoutingFee => Route::EstimateRoutingFee,
        Resource::Events => {
            return ticket
                .map(Admitted::Stream)
                .ok_or(unsigned(Refusal::Unauthorized));
        }
        Resource::Invoice(segment) => Route::Invoice(PaymentHash(hex32(segment)?)),
        Resource::Invoices => Route::NewInvoice,
        Resource::LnurlInvoices => Route::NewLnurlInvoice,
        Resource::Node => Route::Node,
        Resource::OnchainFeeEstimates => Route::OnchainFeeEstimates,
        Resource::OnchainPayment(segment) => Route::OnchainPayment(OnchainSendId(hex32(segment)?)),
        Resource::OnchainPayments => Route::NewOnchainPayment,
        Resource::Payment(segment) => Route::Payment(PaymentHash(hex32(segment)?)),
        Resource::Payments => Route::NewPayment,
        Resource::PreflightOnchainPayment => Route::PreflightOnchainPayment,
        Resource::PreflightOnchainTiers => Route::PreflightOnchainTiers,
        Resource::PreflightSend => Route::PreflightSend,
        Resource::Session => {
            return nonce
                .map(Admitted::Exchange)
                .ok_or(unsigned(Refusal::BadNonce));
        }
        Resource::Ticket => {
            return session
                .zip(signing)
                .map(|(session, signing)| Admitted::Ticket(session, signing))
                .ok_or(unsigned(Refusal::Unauthorized));
        }
    };
    signing
        .map(|signing| Admitted::Forward(route, signing))
        .ok_or(unsigned(Refusal::Unauthorized))
}

/// Admits `head` at `now`; only a request that passes every check spends a ticket.
pub fn admit(
    head: &Parts,
    credentials: &mut Credentials,
    config: &Config,
    now: Instant,
) -> Admission {
    credentials.forget_expired(now);
    let unauthorized = Admission::Refuse {
        refusal: Refusal::Unauthorized,
        signing: None,
    };
    match check(head, credentials, config) {
        Err((refusal, signing)) => Admission::Refuse { refusal, signing },
        Ok(Admitted::Asset(asset)) => Admission::Serve(asset),
        Ok(Admitted::Exchange(nonce)) => Admission::Exchange { nonce },
        Ok(Admitted::Forward(route, signing)) => Admission::Forward { route, signing },
        Ok(Admitted::Stream(index)) => credentials
            .redeem(index)
            .map_or(unauthorized, |session| Admission::Stream { session }),
        Ok(Admitted::Ticket(session, signing)) => Admission::Ticket { session, signing },
    }
}

/// Where a `Location` the daemon answered with points on the bridge: under `/api`, when it
/// names a read the bridge forwards.
pub fn bridge_location(daemon: &str) -> Option<String> {
    let path = format!("/api{daemon}");
    let forwarded = match Resource::of(&path, false, &[])? {
        Resource::Activity | Resource::Balance | Resource::Channels | Resource::Node => true,
        Resource::Addresses
        | Resource::Asset(_)
        | Resource::BumpOnchainPayment(_)
        | Resource::CloseChannel(_)
        | Resource::EstimateRoutingFee
        | Resource::Events
        | Resource::Invoices
        | Resource::LnurlInvoices
        | Resource::OnchainFeeEstimates
        | Resource::OnchainPayments
        | Resource::Payments
        | Resource::PreflightOnchainPayment
        | Resource::PreflightOnchainTiers
        | Resource::PreflightSend
        | Resource::Session
        | Resource::Ticket => false,
        Resource::Invoice(id) | Resource::OnchainPayment(id) | Resource::Payment(id) => {
            hex::decode::<32>(id.as_bytes()).is_some()
        }
    };
    forwarded.then_some(path)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionRequest {
    id: String,
}

/// The link id an exchange's body presents.
///
/// # Errors
///
/// [`Refusal::BadSession`]: the body does not parse, has no `id`, or its `id` is not 64
/// lowercase hex digits.
pub fn exchange_id(body: &[u8]) -> Result<LinkId, Refusal> {
    serde_json::from_slice::<SessionRequest>(body)
        .ok()
        .and_then(|request| LinkId::from_hex(request.id.as_bytes()))
        .ok_or(Refusal::BadSession)
}

#[cfg(test)]
mod tests;
