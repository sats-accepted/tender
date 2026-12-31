//! Spec 01, The API: the CLI's client of the daemon, over its Unix socket. Wire types from
//! `tender_api` are constructed and converted at this boundary alone.

use std::collections::VecDeque;
use std::fmt::{self, Write as _};
use std::io;
use std::path::PathBuf;

use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::client::conn::http1;
use hyper::header::{ACCEPT, CONTENT_TYPE, HOST, HeaderMap, LOCATION};
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tender_api::sse::{Event, Parser, TooLong};
use tender_api::{
    self as wire, MsatString, PROBLEM_CHANNEL_ALREADY_CLOSING, PROBLEM_ONCHAIN_PAYMENT_DUPLICATE,
    PROBLEM_ONCHAIN_PAYMENT_EXISTS, PROBLEM_ONCHAIN_PAYMENT_ID_CONFLICT,
    PROBLEM_OTHER_INVOICE_SENT, PROBLEM_PAYMENT_EXISTS, PROBLEM_STOPPING, ProblemDetails,
};
use tender_core::fee_rate::SatPerKvb;
use tender_core::onchain_send::FeeSelection;
use tokio::net::UnixStream;

use tender_core::fee_rate::SatPerVb;

use crate::domain::{
    ActivityPage, Address, Balance, Channel, CloseAccepted, CloseMode, Cursor, EventError, Hex32,
    InvalidResponse, Invoice, InvoicePage, InvoiceRequest, LnurlInvoice, LnurlInvoiceRequest, Made,
    Node, OnchainPayment, OnchainPaymentRequest, OnchainSendId, Payment, PaymentHash,
    PaymentRequest, Recovery, SendAmount, StreamEvent, parse_event,
};

/// RFC 9457 Problem Details as the CLI formats one, with the answer's `Location`.
#[derive(Debug)]
pub struct Problem {
    details: ProblemDetails,
    location: Option<String>,
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let details = &self.details;
        write!(
            f,
            "{} ({}). {}",
            details.title, details.kind, details.detail
        )?;
        details
            .fields
            .iter()
            .try_for_each(|(field, value)| match value {
                Value::String(text) => write!(f, "\n  {field}: {text}"),
                value => write!(f, "\n  {field}: {value}"),
            })?;
        if let Some(location) = &self.location {
            write!(f, "\n  Location: {location}")?;
        }
        details
            .causes
            .iter()
            .try_for_each(|cause| write!(f, "\n  because: {cause}"))
    }
}

/// How a problem the daemon answered with breaks the API contract.
#[derive(Debug, Eq, PartialEq, thiserror::Error)]
pub enum BrokenProblem {
    #[error("it has no {member}")]
    HashMissing { member: &'static str },
    #[error("it has no {member}")]
    IdMissing { member: &'static str },
    #[error("its {member} is {found}, not a payment hash")]
    NotAHash { member: &'static str, found: String },
    #[error("its {member} is {found}, not an on-chain payment id")]
    NotAnOnchainId { member: &'static str, found: String },
    #[error("it has no Location")]
    Unlocated,
}

/// An on-chain send the wallet already has that a refused `POST /onchain-payments` names.
#[derive(Debug)]
pub enum EarlierOnchainSend {
    /// Another open send to the same address and amount may still confirm.
    Duplicate {
        existing_id: OnchainSendId,
        path: String,
        refusal: ClientError,
    },
    /// A send under this id already exists and cannot be retried.
    Exists(String),
    /// This id belongs to a different on-chain send request.
    IdConflict { path: String, refusal: ClientError },
}

/// A send the wallet already made that a refused send names.
#[derive(Debug)]
pub enum EarlierSend {
    /// The send to the invoice, at this path.
    Exists(String),
    /// `sent`, another invoice the text names, has a send at `path`; the request would pay `pays`;
    /// `refusal` is the answer that says so.
    Other {
        pays: PaymentHash,
        sent: PaymentHash,
        path: String,
        refusal: ClientError,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("the daemon answered {method} {path} with {status}: {problem}")]
    Answered {
        method: Method,
        path: String,
        status: StatusCode,
        problem: Box<Problem>,
    },
    #[error(
        "the daemon answered {method} {path} with {status} and a body that is no problem: {body}"
    )]
    AnsweredUnexplained {
        method: Method,
        path: String,
        status: StatusCode,
        body: String,
    },
    #[error("reading the daemon's answer to {method} {path}")]
    Body {
        method: Method,
        path: String,
        #[source]
        source: hyper::Error,
    },
    #[error("building {method} {path}")]
    Build {
        method: Method,
        path: String,
        #[source]
        source: hyper::http::Error,
    },
    #[error("connecting to the daemon at {socket}; is tenderd running?")]
    Connect {
        socket: String,
        #[source]
        source: io::Error,
    },
    #[error("encoding the request body for {method} {path}")]
    Encode {
        method: Method,
        path: String,
        #[source]
        source: serde_json::Error,
    },
    #[error(transparent)]
    Event(#[from] EventError),
    #[error("the daemon's answer to {method} {path} broke the API contract")]
    Invalid {
        method: Method,
        path: String,
        #[source]
        source: InvalidResponse,
    },
    #[error("the daemon's {kind} answer breaks the API contract: {broken}")]
    InvalidProblem {
        kind: &'static str,
        broken: BrokenProblem,
        #[source]
        answer: Box<ClientError>,
    },
    #[error("the daemon's answer to {method} {path} is not what the API describes")]
    Json {
        method: Method,
        path: String,
        #[source]
        source: serde_json::Error,
    },
    #[error("sending {method} {path} to the daemon")]
    Request {
        method: Method,
        path: String,
        #[source]
        source: hyper::Error,
    },
    #[error("reading the daemon's event stream")]
    Stream(#[source] TooLong),
}

impl ClientError {
    /// The channel to close is already closing.
    pub fn already_closing(&self) -> bool {
        matches!(
            self,
            Self::Answered { problem, .. }
                if problem.details.kind == PROBLEM_CHANNEL_ALREADY_CLOSING
        )
    }

    /// The daemon is not there to answer, or is stopping, so it may serve again: a request
    /// that cannot be sent or answered in full is one its daemon went away under.
    pub fn unavailable(&self) -> bool {
        match self {
            Self::Answered { problem, .. } => problem.details.kind == PROBLEM_STOPPING,
            Self::AnsweredUnexplained { .. }
            | Self::Build { .. }
            | Self::Encode { .. }
            | Self::Event(_)
            | Self::Invalid { .. }
            | Self::InvalidProblem { .. }
            | Self::Json { .. }
            | Self::Stream(_) => false,
            Self::Body { .. } | Self::Request { .. } => true,
            Self::Connect { source, .. } => matches!(
                source.kind(),
                io::ErrorKind::ConnectionRefused
                    | io::ErrorKind::NotFound
                    | io::ErrorKind::WouldBlock
            ),
        }
    }

    /// The earlier send this refusal names.
    ///
    /// # Errors
    ///
    /// This error itself if it names none, or [`ClientError::InvalidProblem`] for a
    /// `payment-exists` or `other-invoice-sent` answer with no `Location`, or for an
    /// `other-invoice-sent` one whose `payment_hash` or `sent_payment_hash` is missing or not a
    /// payment hash.
    pub fn earlier_send(self) -> Result<EarlierSend, Self> {
        let Self::Answered { problem, .. } = &self else {
            return Err(self);
        };
        let invalid = |kind, broken, answer| Self::InvalidProblem {
            kind,
            broken,
            answer: Box::new(answer),
        };
        match problem.details.kind.as_str() {
            PROBLEM_OTHER_INVOICE_SENT => match other_sent(problem) {
                Err(broken) => Err(invalid(PROBLEM_OTHER_INVOICE_SENT, broken, self)),
                Ok((pays, sent, path)) => Ok(EarlierSend::Other {
                    pays,
                    sent,
                    path,
                    refusal: self,
                }),
            },
            PROBLEM_PAYMENT_EXISTS => match located(problem) {
                Err(broken) => Err(invalid(PROBLEM_PAYMENT_EXISTS, broken, self)),
                Ok(path) => Ok(EarlierSend::Exists(path)),
            },
            _ => Err(self),
        }
    }

    /// The earlier on-chain send this refusal names.
    ///
    /// # Errors
    ///
    /// This error itself if it names none, or [`ClientError::InvalidProblem`] when a conflict
    /// problem breaks its `Location` or `existing_id` contract.
    pub fn earlier_onchain_send(self) -> Result<EarlierOnchainSend, Self> {
        let Self::Answered { problem, .. } = &self else {
            return Err(self);
        };
        let invalid = |kind, broken, answer| Self::InvalidProblem {
            kind,
            broken,
            answer: Box::new(answer),
        };
        match problem.details.kind.as_str() {
            PROBLEM_ONCHAIN_PAYMENT_DUPLICATE => match duplicate_onchain(problem) {
                Err(broken) => Err(invalid(PROBLEM_ONCHAIN_PAYMENT_DUPLICATE, broken, self)),
                Ok((existing_id, path)) => Ok(EarlierOnchainSend::Duplicate {
                    existing_id,
                    path,
                    refusal: self,
                }),
            },
            PROBLEM_ONCHAIN_PAYMENT_EXISTS => match located(problem) {
                Err(broken) => Err(invalid(PROBLEM_ONCHAIN_PAYMENT_EXISTS, broken, self)),
                Ok(path) => Ok(EarlierOnchainSend::Exists(path)),
            },
            PROBLEM_ONCHAIN_PAYMENT_ID_CONFLICT => match located(problem) {
                Err(broken) => Err(invalid(PROBLEM_ONCHAIN_PAYMENT_ID_CONFLICT, broken, self)),
                Ok(path) => Ok(EarlierOnchainSend::IdConflict {
                    path,
                    refusal: self,
                }),
            },
            _ => Err(self),
        }
    }
}

/// The path of the send `problem` names.
fn located(problem: &Problem) -> Result<String, BrokenProblem> {
    problem
        .location
        .clone()
        .filter(|location| !location.is_empty())
        .ok_or(BrokenProblem::Unlocated)
}

/// The invoice an `other-invoice-sent` answer would pay, the one it sent to, and that send's
/// path.
fn other_sent(problem: &Problem) -> Result<(PaymentHash, PaymentHash, String), BrokenProblem> {
    let hash = |member: &'static str| {
        let value = problem
            .details
            .fields
            .get(member)
            .ok_or(BrokenProblem::HashMissing { member })?;
        value
            .as_str()
            .and_then(|text| text.parse().ok())
            .ok_or_else(|| BrokenProblem::NotAHash {
                member,
                found: value.to_string(),
            })
    };
    Ok((
        hash("payment_hash")?,
        hash("sent_payment_hash")?,
        located(problem)?,
    ))
}

/// The existing send id and path an `onchain-payment-duplicate` refusal carries.
fn duplicate_onchain(problem: &Problem) -> Result<(OnchainSendId, String), BrokenProblem> {
    let member = "existing_id";
    let value = problem
        .details
        .fields
        .get(member)
        .ok_or(BrokenProblem::IdMissing { member })?;
    let existing_id = value
        .as_str()
        .and_then(|text| text.parse().ok())
        .ok_or_else(|| BrokenProblem::NotAnOnchainId {
            member,
            found: value.to_string(),
        })?;
    Ok((existing_id, located(problem)?))
}

/// The answer's `Location`, if it holds a non-empty one.
fn location(headers: &HeaderMap) -> Option<String> {
    headers
        .get(LOCATION)
        .and_then(|location| location.to_str().ok())
        .filter(|location| !location.is_empty())
        .map(str::to_string)
}

/// The daemon's API, at its socket.
pub struct Client {
    socket: PathBuf,
}

/// A resource the daemon answered with, and where it lives.
pub struct Answer<T> {
    pub location: Option<String>,
    pub resource: T,
}

impl Client {
    pub fn new(socket: PathBuf) -> Self {
        Self { socket }
    }

    /// A connection of its own for one request, as the CLI makes few.
    async fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<String>,
        accept: &str,
    ) -> Result<Response<Incoming>, ClientError> {
        let stream =
            UnixStream::connect(&self.socket)
                .await
                .map_err(|source| ClientError::Connect {
                    socket: self.socket.display().to_string(),
                    source,
                })?;
        let failed = |source| ClientError::Request {
            method: method.clone(),
            path: path.to_string(),
            source,
        };
        let (mut sender, connection) = http1::handshake(TokioIo::new(stream))
            .await
            .map_err(failed)?;
        // It ends with the response, or with its connection's end.
        tokio::spawn(connection);
        let request = Request::builder()
            .method(method.clone())
            .uri(path)
            .header(HOST, "tenderd")
            .header(ACCEPT, accept);
        let request = match body {
            None => request.body(Full::new(Bytes::new())),
            Some(body) => request
                .header(CONTENT_TYPE, "application/json")
                .body(Full::new(Bytes::from(body))),
        }
        .map_err(|source| ClientError::Build {
            method: method.clone(),
            path: path.to_string(),
            source,
        })?;
        sender.send_request(request).await.map_err(failed)
    }

    /// The resource `method` on `path` answers with, or the problem it answers with instead.
    async fn call<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<String>,
    ) -> Result<Answer<T>, ClientError> {
        let response = self
            .send(method.clone(), path, body, "application/json")
            .await?;
        let status = response.status();
        let location = location(response.headers());
        let bytes = body_of(response, &method, path).await?;
        if !status.is_success() {
            return Err(refused(method, path, status, location, &bytes));
        }
        let resource = serde_json::from_slice(&bytes).map_err(|source| ClientError::Json {
            method,
            path: path.to_string(),
            source,
        })?;
        Ok(Answer { location, resource })
    }

    async fn get_wire<W: DeserializeOwned>(&self, path: &str) -> Result<W, ClientError> {
        Ok(self.call(Method::GET, path, None).await?.resource)
    }

    async fn post_wire<Req: Serialize, Res: DeserializeOwned>(
        &self,
        path: &str,
        body: &Req,
    ) -> Result<Answer<Res>, ClientError> {
        let encoded = serde_json::to_string(body).map_err(|source| ClientError::Encode {
            method: Method::POST,
            path: path.to_string(),
            source,
        })?;
        self.call(Method::POST, path, Some(encoded)).await
    }

    pub async fn create_address(&self) -> Result<Address, ClientError> {
        let path = "/addresses";
        let answer: Answer<wire::Address> = self.call(Method::POST, path, None).await?;
        Address::try_from(answer.resource).map_err(|source| invalid(Method::POST, path, source))
    }

    pub async fn node(&self) -> Result<Node, ClientError> {
        let path = "/node";
        let raw: wire::Node = self.get_wire(path).await?;
        Node::try_from(raw).map_err(|source| invalid(Method::GET, path, source))
    }

    pub async fn balance(&self) -> Result<Balance, ClientError> {
        let path = "/balance";
        let raw: wire::Balance = self.get_wire(path).await?;
        Balance::try_from(raw).map_err(|source| invalid(Method::GET, path, source))
    }

    pub async fn channels(&self) -> Result<Vec<Channel>, ClientError> {
        let path = "/channels";
        let raw: wire::Channels = self.get_wire(path).await?;
        raw.channels
            .into_iter()
            .map(Channel::try_from)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|source| invalid(Method::GET, path, source))
    }

    /// Asks the daemon to close `channel_id`; `channel_closed` reports how it ends.
    pub async fn close_channel(
        &self,
        channel_id: &Hex32,
        mode: CloseMode,
    ) -> Result<CloseAccepted, ClientError> {
        let path = format!("/channels/{channel_id}/close");
        let request = wire::CloseChannelRequest { mode: mode.into() };
        let answer: Answer<wire::CloseChannelResponse> = self.post_wire(&path, &request).await?;
        CloseAccepted::try_from(answer.resource)
            .map_err(|source| invalid(Method::POST, &path, source))
    }

    /// Asks the daemon to sweep the outputs of force-closed channels from the seed.
    pub async fn recover(
        &self,
        fee_rate: Option<SatPerVb>,
        dry_run: bool,
    ) -> Result<Recovery, ClientError> {
        let path = "/recover";
        let request = wire::RecoverRequest {
            fee_rate_sat_per_vb: fee_rate.map(SatPerVb::get),
            dry_run,
        };
        let answer: Answer<wire::RecoverResponse> = self.post_wire(path, &request).await?;
        Recovery::try_from(answer.resource).map_err(|source| invalid(Method::POST, path, source))
    }

    pub async fn activity(&self, cursor: Option<&Cursor>) -> Result<ActivityPage, ClientError> {
        let path = listing("/activity", cursor);
        let raw: wire::ActivityPage = self.get_wire(&path).await?;
        ActivityPage::try_from(raw).map_err(|source| invalid(Method::GET, &path, source))
    }

    pub async fn invoices(&self, cursor: Option<&Cursor>) -> Result<InvoicePage, ClientError> {
        let path = listing("/invoices", cursor);
        let raw: wire::Invoices = self.get_wire(&path).await?;
        InvoicePage::try_from(raw).map_err(|source| invalid(Method::GET, &path, source))
    }

    pub async fn create_invoice(
        &self,
        request: &InvoiceRequest,
    ) -> Result<Answer<Made>, ClientError> {
        let path = "/invoices";
        let body = wire::NewInvoice {
            amount_msat: MsatString(request.amount),
            description: request.description.clone(),
            expiry_secs: request.expiry_secs,
        };
        let answer: Answer<wire::Invoice> = self.post_wire(path, &body).await?;
        let resource = Made::try_from(answer.resource)
            .map_err(|source| invalid(Method::POST, path, source))?;
        Ok(Answer {
            location: answer.location,
            resource,
        })
    }

    pub async fn invoice(&self, path: &str) -> Result<Invoice, ClientError> {
        let raw: wire::Invoice = self.get_wire(path).await?;
        Invoice::try_from(raw).map_err(|source| invalid(Method::GET, path, source))
    }

    /// Asks the daemon for an invoice from an LNURL-pay service; nothing is paid.
    pub async fn create_lnurl_invoice(
        &self,
        request: &LnurlInvoiceRequest,
    ) -> Result<LnurlInvoice, ClientError> {
        let path = "/lnurl-invoices";
        let (amount_msat, all) = sized(Some(request.amount));
        let body = wire::NewLnurlInvoice {
            target: request.target.to_string(),
            amount_msat,
            all,
            max_routing_fee_msat: request.max_routing_fee.map(|fee| MsatString(fee.0)),
        };
        let answer: Answer<wire::LnurlInvoice> = self.post_wire(path, &body).await?;
        LnurlInvoice::try_from(answer.resource)
            .map_err(|source| invalid(Method::POST, path, source))
    }

    pub async fn create_payment(
        &self,
        request: &PaymentRequest,
    ) -> Result<Answer<Payment>, ClientError> {
        let path = "/payments";
        let (amount_msat, all) = sized(request.amount);
        let body = wire::NewPayment {
            bolt11: request.bolt11.clone(),
            amount_msat,
            all,
            max_routing_fee_msat: request.max_routing_fee.map(|fee| MsatString(fee.0)),
        };
        let answer: Answer<wire::Payment> = self.post_wire(path, &body).await?;
        let resource = Payment::try_from(answer.resource)
            .map_err(|source| invalid(Method::POST, path, source))?;
        Ok(Answer {
            location: answer.location,
            resource,
        })
    }

    pub async fn payment(&self, path: &str) -> Result<Payment, ClientError> {
        let raw: wire::Payment = self.get_wire(path).await?;
        Payment::try_from(raw).map_err(|source| invalid(Method::GET, path, source))
    }

    pub async fn create_onchain_payment(
        &self,
        request: &OnchainPaymentRequest,
    ) -> Result<Answer<OnchainPayment>, ClientError> {
        let path = "/onchain-payments";
        let (amount_msat, all) = match request.amount {
            SendAmount::All => (None, true),
            SendAmount::Exact(amount) => (Some(MsatString(amount)), false),
        };
        let (fee_priority, fee_rate_sat_per_kvb, below_estimate) = match request.fee {
            None => (None, None, false),
            Some(FeeSelection::Custom(named)) => {
                (None, Some(named.rate.get()), named.below_estimate)
            }
            Some(FeeSelection::Priority(priority)) => (Some(priority.into()), None, false),
        };
        let body = wire::NewOnchainPayment {
            id: request.id.to_string(),
            address: request.address.clone(),
            amount_msat,
            all,
            fee_priority,
            fee_rate_sat_per_kvb,
            below_estimate,
            send_anyway: request.send_anyway,
        };
        let answer: Answer<wire::OnchainPayment> = self.post_wire(path, &body).await?;
        let resource = OnchainPayment::try_from(answer.resource)
            .map_err(|source| invalid(Method::POST, path, source))?;
        Ok(Answer {
            location: answer.location,
            resource,
        })
    }

    pub async fn onchain_payment(&self, path: &str) -> Result<OnchainPayment, ClientError> {
        let raw: wire::OnchainPayment = self.get_wire(path).await?;
        OnchainPayment::try_from(raw).map_err(|source| invalid(Method::GET, path, source))
    }

    pub async fn bump_onchain_payment(
        &self,
        id: &str,
        fee_rate: SatPerKvb,
    ) -> Result<OnchainPayment, ClientError> {
        let path = format!("/onchain-payments/{id}/bump");
        let body = wire::BumpOnchainPayment {
            fee_rate_sat_per_kvb: fee_rate.get(),
        };
        let answer: Answer<wire::OnchainPayment> = self.post_wire(&path, &body).await?;
        OnchainPayment::try_from(answer.resource)
            .map_err(|source| invalid(Method::POST, &path, source))
    }

    /// The daemon's event stream, from now on.
    pub async fn events(&self) -> Result<Events, ClientError> {
        let path = "/events";
        let response = self
            .send(Method::GET, path, None, "text/event-stream")
            .await?;
        let status = response.status();
        if !status.is_success() {
            let location = location(response.headers());
            let bytes = body_of(response, &Method::GET, path).await?;
            return Err(refused(Method::GET, path, status, location, &bytes));
        }
        Ok(Events {
            body: response.into_body(),
            parser: Parser::default(),
            ready: VecDeque::new(),
        })
    }
}

/// `amount` as the `amount_msat` and `all` of a request body.
fn sized(amount: Option<SendAmount>) -> (Option<MsatString>, bool) {
    match amount {
        Some(SendAmount::All) => (None, true),
        Some(SendAmount::Exact(amount)) => (Some(MsatString(amount)), false),
        None => (None, false),
    }
}

/// `path`, asking for the page at `cursor`, percent-encoded so it stays one query value.
fn listing(path: &str, cursor: Option<&Cursor>) -> String {
    cursor.map_or_else(
        || path.to_string(),
        |cursor| {
            cursor
                .to_string()
                .bytes()
                .fold(format!("{path}?cursor="), |mut query, byte| {
                    if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                        query.push(char::from(byte));
                    } else {
                        let _ = write!(query, "%{byte:02X}");
                    }
                    query
                })
        },
    )
}

fn invalid(method: Method, path: &str, source: InvalidResponse) -> ClientError {
    ClientError::Invalid {
        method,
        path: path.to_string(),
        source,
    }
}

async fn body_of(
    response: Response<Incoming>,
    method: &Method,
    path: &str,
) -> Result<Bytes, ClientError> {
    Ok(response
        .into_body()
        .collect()
        .await
        .map_err(|source| ClientError::Body {
            method: method.clone(),
            path: path.to_string(),
            source,
        })?
        .to_bytes())
}

/// The error a failed answer is: its problem and `Location`, or its status and body where it
/// holds no problem.
fn refused(
    method: Method,
    path: &str,
    status: StatusCode,
    location: Option<String>,
    body: &[u8],
) -> ClientError {
    match serde_json::from_slice::<ProblemDetails>(body) {
        Err(_) => ClientError::AnsweredUnexplained {
            method,
            path: path.to_string(),
            status,
            body: String::from_utf8_lossy(body).into_owned(),
        },
        Ok(details) => ClientError::Answered {
            method,
            path: path.to_string(),
            status,
            problem: Box::new(Problem { details, location }),
        },
    }
}

/// The daemon's events, validated into domain [`StreamEvent`]s as they arrive.
pub struct Events {
    body: Incoming,
    parser: Parser,
    ready: VecDeque<Event>,
}

impl Events {
    /// The next event; `None` once the daemon ends the stream.
    pub async fn next(&mut self) -> Result<Option<StreamEvent>, ClientError> {
        loop {
            if let Some(event) = self.ready.pop_front() {
                return Ok(Some(parse_event(&event.kind, &event.data)?));
            }
            let Some(frame) = self.body.frame().await else {
                return Ok(None);
            };
            let frame = frame.map_err(|source| ClientError::Body {
                method: Method::GET,
                path: "/events".to_string(),
                source,
            })?;
            if let Some(data) = frame.data_ref() {
                self.ready
                    .extend(self.parser.push(data).map_err(ClientError::Stream)?);
            }
        }
    }
}

/// A `409` the daemon answered a `POST /payments` with: a problem of type `kind`, with `fields`
/// and `location`.
#[cfg(test)]
pub fn conflict(kind: &str, fields: &Value, location: Option<&str>) -> ClientError {
    let mut problem = serde_json::json!({
        "type": kind, "title": "t", "detail": "d", "status": 409, "causes": ["c"]
    });
    if let (Some(problem), Some(fields)) = (problem.as_object_mut(), fields.as_object()) {
        problem.extend(fields.clone());
    }
    ClientError::Answered {
        method: Method::POST,
        path: "/payments".to_string(),
        status: StatusCode::CONFLICT,
        problem: Box::new(Problem {
            details: serde_json::from_value(problem).unwrap(),
            location: location.map(str::to_string),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAYS: &str = "07070707070707070707070707070707070707070707070707070707070707a7";
    const SENT: &str = "09090909090909090909090909090909090909090909090909090909090909c9";
    const AT: &str = "/payments/09090909090909090909090909090909090909090909090909090909090909c9";

    fn other_sent(fields: &Value, location: Option<&str>) -> ClientError {
        conflict(PROBLEM_OTHER_INVOICE_SENT, fields, location)
    }

    fn both() -> Value {
        serde_json::json!({ "payment_hash": PAYS, "sent_payment_hash": SENT })
    }

    #[test]
    fn a_problem_with_a_location_renders_it_before_its_causes() {
        let rendered = conflict(PROBLEM_PAYMENT_EXISTS, &Value::Null, Some(AT)).to_string();
        assert!(
            rendered.ends_with(&format!("\n  Location: {AT}\n  because: c")),
            "{rendered}"
        );
        let rendered = conflict(PROBLEM_PAYMENT_EXISTS, &Value::Null, None).to_string();
        assert!(!rendered.contains("Location"), "{rendered}");
    }

    #[test]
    fn a_payment_exists_answer_names_the_send_at_its_location() {
        let found = conflict(PROBLEM_PAYMENT_EXISTS, &Value::Null, Some(AT)).earlier_send();
        assert!(
            matches!(found, Ok(EarlierSend::Exists(ref path)) if path == AT),
            "{found:?}"
        );
    }

    #[test]
    fn an_other_invoice_sent_answer_names_both_payments_and_the_send() {
        let found = other_sent(&both(), Some(AT)).earlier_send();
        let Ok(EarlierSend::Other {
            pays,
            sent,
            path,
            refusal: ClientError::Answered { problem, .. },
        }) = found
        else {
            panic!("{found:?}");
        };
        assert_eq!(
            (
                pays.to_string(),
                sent.to_string(),
                path,
                problem.details.kind
            ),
            (
                PAYS.to_string(),
                SENT.to_string(),
                AT.to_string(),
                PROBLEM_OTHER_INVOICE_SENT.to_string()
            )
        );
    }

    #[test]
    fn an_earlier_send_answer_that_breaks_the_contract_is_refused_with_the_answer() {
        let not_a_hash = |member: &'static str, found: &str| BrokenProblem::NotAHash {
            member,
            found: found.to_string(),
        };
        let short = SENT.chars().skip(1).collect::<String>();
        let cases = [
            (
                conflict(PROBLEM_PAYMENT_EXISTS, &Value::Null, None),
                PROBLEM_PAYMENT_EXISTS,
                BrokenProblem::Unlocated,
            ),
            (
                conflict(PROBLEM_PAYMENT_EXISTS, &Value::Null, Some("")),
                PROBLEM_PAYMENT_EXISTS,
                BrokenProblem::Unlocated,
            ),
            (
                other_sent(&both(), None),
                PROBLEM_OTHER_INVOICE_SENT,
                BrokenProblem::Unlocated,
            ),
            (
                other_sent(&both(), Some("")),
                PROBLEM_OTHER_INVOICE_SENT,
                BrokenProblem::Unlocated,
            ),
            (
                other_sent(&serde_json::json!({ "sent_payment_hash": SENT }), Some(AT)),
                PROBLEM_OTHER_INVOICE_SENT,
                BrokenProblem::HashMissing {
                    member: "payment_hash",
                },
            ),
            (
                other_sent(
                    &serde_json::json!({ "payment_hash": PAYS, "sent_payment_hash": 9 }),
                    Some(AT),
                ),
                PROBLEM_OTHER_INVOICE_SENT,
                not_a_hash("sent_payment_hash", "9"),
            ),
            (
                other_sent(
                    &serde_json::json!({ "payment_hash": PAYS.to_uppercase(), "sent_payment_hash": SENT }),
                    Some(AT),
                ),
                PROBLEM_OTHER_INVOICE_SENT,
                not_a_hash("payment_hash", &format!("\"{}\"", PAYS.to_uppercase())),
            ),
            (
                other_sent(
                    &serde_json::json!({ "payment_hash": PAYS, "sent_payment_hash": short }),
                    Some(AT),
                ),
                PROBLEM_OTHER_INVOICE_SENT,
                not_a_hash("sent_payment_hash", &format!("\"{short}\"")),
            ),
        ];
        for (refusal, kind, expected) in cases {
            let found = refusal.earlier_send();
            assert!(
                matches!(
                    found,
                    Err(ClientError::InvalidProblem { kind: found_kind, ref broken, ref answer })
                        if found_kind == kind
                            && *broken == expected
                            && matches!(**answer, ClientError::Answered { ref problem, .. } if problem.details.kind == kind)
                ),
                "{expected}: {found:?}"
            );
        }
    }

    #[test]
    fn a_contract_breach_leads_and_the_daemons_answer_is_its_last_cause() {
        let Err(error) = conflict(PROBLEM_PAYMENT_EXISTS, &Value::Null, None).earlier_send() else {
            panic!("an unlocated payment-exists answer was taken");
        };
        assert_eq!(
            tender_core::report::causes(&error),
            "the daemon's /problems/payment-exists answer breaks the API contract: it has no \
             Location: the daemon answered POST /payments with 409 Conflict: t \
             (/problems/payment-exists). d\n  because: c"
        );
    }

    #[test]
    fn an_empty_location_header_is_no_location() {
        let headers = |value: &'static str| {
            let mut headers = HeaderMap::new();
            headers.insert(LOCATION, hyper::header::HeaderValue::from_static(value));
            headers
        };
        assert_eq!(location(&headers(AT)), Some(AT.to_string()));
        assert_eq!(location(&headers("")), None);
        assert_eq!(location(&HeaderMap::new()), None);
    }

    #[test]
    fn another_refusal_names_no_earlier_send_and_is_given_back() {
        let found = conflict("/problems/id-reused", &Value::Null, Some(AT)).earlier_send();
        assert!(
            matches!(found, Err(ClientError::Answered { ref problem, .. }) if problem.details.kind == "/problems/id-reused"),
            "{found:?}"
        );
        let found = answered(PROBLEM_STOPPING).earlier_send();
        assert!(
            matches!(found, Err(ClientError::Answered { .. })),
            "{found:?}"
        );
        let found = connect(io::ErrorKind::NotFound).earlier_send();
        assert!(
            matches!(found, Err(ClientError::Connect { .. })),
            "{found:?}"
        );
    }

    fn answered(kind: &str) -> ClientError {
        let problem: ProblemDetails = serde_json::from_value(serde_json::json!({
            "type": kind, "title": "t", "detail": "d", "status": 503, "causes": []
        }))
        .unwrap();
        ClientError::Answered {
            method: Method::GET,
            path: "/events".to_string(),
            status: StatusCode::SERVICE_UNAVAILABLE,
            problem: Box::new(Problem {
                details: problem,
                location: None,
            }),
        }
    }

    fn connect(kind: io::ErrorKind) -> ClientError {
        ClientError::Connect {
            socket: "/run/tenderd.sock".to_string(),
            source: kind.into(),
        }
    }

    #[test]
    fn a_stopping_daemon_is_away_and_one_whose_events_ended_is_not() {
        assert!(answered(PROBLEM_STOPPING).unavailable());
        assert!(!answered("/problems/events-ended").unavailable());
    }

    #[test]
    fn a_socket_gone_or_refusing_is_away_and_one_forbidden_is_not() {
        assert!(connect(io::ErrorKind::NotFound).unavailable());
        assert!(connect(io::ErrorKind::ConnectionRefused).unavailable());
        assert!(!connect(io::ErrorKind::PermissionDenied).unavailable());
    }

    #[test]
    fn onchain_conflicts_decode_location_and_existing_id_or_refuse_contract_breach() {
        let id = "ab".repeat(32);
        let at = format!("/onchain-payments/{id}");
        let dup = conflict(
            PROBLEM_ONCHAIN_PAYMENT_DUPLICATE,
            &serde_json::json!({ "existing_id": id }),
            Some(&at),
        )
        .earlier_onchain_send();
        assert!(matches!(
            dup,
            Ok(EarlierOnchainSend::Duplicate {
                existing_id,
                path,
                ..
            }) if existing_id.to_string() == id && path == at
        ));

        let exists = conflict(PROBLEM_ONCHAIN_PAYMENT_EXISTS, &Value::Null, Some(&at))
            .earlier_onchain_send();
        assert!(matches!(
            exists,
            Ok(EarlierOnchainSend::Exists(path)) if path == at
        ));

        let id_conflict = conflict(PROBLEM_ONCHAIN_PAYMENT_ID_CONFLICT, &Value::Null, Some(&at))
            .earlier_onchain_send();
        assert!(matches!(
            id_conflict,
            Ok(EarlierOnchainSend::IdConflict { path, .. }) if path == at
        ));

        for (problem, expected) in [
            (
                conflict(PROBLEM_ONCHAIN_PAYMENT_DUPLICATE, &Value::Null, Some(&at)),
                BrokenProblem::IdMissing {
                    member: "existing_id",
                },
            ),
            (
                conflict(
                    PROBLEM_ONCHAIN_PAYMENT_DUPLICATE,
                    &serde_json::json!({ "existing_id": "bad" }),
                    Some(&at),
                ),
                BrokenProblem::NotAnOnchainId {
                    member: "existing_id",
                    found: "\"bad\"".to_string(),
                },
            ),
            (
                conflict(
                    PROBLEM_ONCHAIN_PAYMENT_DUPLICATE,
                    &serde_json::json!({ "existing_id": id }),
                    None,
                ),
                BrokenProblem::Unlocated,
            ),
            (
                conflict(PROBLEM_ONCHAIN_PAYMENT_EXISTS, &Value::Null, None),
                BrokenProblem::Unlocated,
            ),
            (
                conflict(PROBLEM_ONCHAIN_PAYMENT_ID_CONFLICT, &Value::Null, Some("")),
                BrokenProblem::Unlocated,
            ),
        ] {
            let found = problem.earlier_onchain_send();
            assert!(
                matches!(
                    found,
                    Err(ClientError::InvalidProblem { ref broken, .. }) if *broken == expected
                ),
                "{expected}: {found:?}"
            );
        }
    }

    #[test]
    fn a_cursor_stays_one_query_value() {
        let at = |cursor: &str| listing("/activity", Some(&cursor.parse().unwrap()));
        assert_eq!(listing("/invoices", None), "/invoices");
        assert_eq!(at("activity.0a1f"), "/activity?cursor=activity.0a1f");
        assert_eq!(
            at("a b&cursor=c#%é"),
            "/activity?cursor=a%20b%26cursor%3Dc%23%25%C3%A9"
        );
    }

    struct RemoveOnDrop(PathBuf);
    impl Drop for RemoveOnDrop {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    async fn read_http_request(stream: &mut tokio::net::UnixStream) -> String {
        use tokio::io::AsyncReadExt;

        let mut buf = Vec::new();
        let mut chunk = [0_u8; 1024];
        let header_end = loop {
            let n = stream.read(&mut chunk).await.unwrap();
            assert!(n > 0, "unexpected EOF reading request headers");
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let headers = std::str::from_utf8(&buf[..header_end]).unwrap();
        let content_length = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().unwrap())
            })
            .unwrap_or(0);
        while buf.len() < header_end + content_length {
            let n = stream.read(&mut chunk).await.unwrap();
            assert!(n > 0, "unexpected EOF reading request body");
            buf.extend_from_slice(&chunk[..n]);
        }
        String::from_utf8(buf).unwrap()
    }

    #[tokio::test]
    async fn bump_onchain_payment_posts_rate_and_decodes_response_and_problem() {
        use tokio::io::AsyncWriteExt;
        use tokio::net::UnixListener;

        let id = "ab".repeat(32);
        let expected_path = format!("/onchain-payments/{id}/bump");
        let socket =
            std::env::temp_dir().join(format!("tender-cli-bump-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&socket);
        let _cleanup = RemoveOnDrop(socket.clone());
        let listener = UnixListener::bind(&socket).unwrap();
        let client = Client::new(socket);

        let expected_path_clone = expected_path.clone();
        let id_clone = id.clone();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let req = read_http_request(&mut stream).await;
            assert!(req.starts_with(&format!("POST {expected_path_clone} HTTP/1.1\r\n")));
            assert!(req.ends_with(r#"{"fee_rate_sat_per_kvb":15000}"#));
            let body = serde_json::json!({
                "id": id_clone,
                "address": "bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080",
                "amount_msat": "50000000",
                "fee_rate_sat_per_kvb": 15000,
                "estimate_sat_per_kvb": 4000,
                "state": "confirming",
                "txid": "cd".repeat(32),
                "fee_msat": "2100000",
                "confirmations": 0
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(resp.as_bytes()).await.unwrap();

            let (mut stream, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut stream).await;
            let problem = serde_json::json!({
                "type": "/problems/bump-fee-rate-too-low",
                "title": "too low",
                "status": 422,
                "detail": "raise it",
                "causes": [],
                "fee_rate_sat_per_kvb": 2000,
                "min_fee_rate_sat_per_kvb": 5000
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 422 Unprocessable Entity\r\ncontent-type: application/problem+json\r\ncontent-length: {}\r\n\r\n{problem}",
                problem.len()
            );
            stream.write_all(resp.as_bytes()).await.unwrap();
        });

        let kvb = |rate| SatPerKvb::new(rate).unwrap();
        let ok = client.bump_onchain_payment(&id, kvb(15_000)).await.unwrap();
        assert_eq!(ok.fee_rate, kvb(15_000));
        assert!(matches!(
            ok.state,
            crate::domain::OnchainPaymentState::Confirming { .. }
        ));

        let err = client
            .bump_onchain_payment(&id, kvb(2_000))
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            ClientError::Answered { status: StatusCode::UNPROCESSABLE_ENTITY, path, problem, .. }
                if path == expected_path && problem.details.kind == "/problems/bump-fee-rate-too-low"
        ));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn close_channel_posts_the_mode_and_reads_already_closing() {
        use tokio::io::AsyncWriteExt;
        use tokio::net::UnixListener;

        let id: Hex32 = "cc".repeat(32).parse().unwrap();
        let socket =
            std::env::temp_dir().join(format!("tender-cli-close-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&socket);
        let _cleanup = RemoveOnDrop(socket.clone());
        let listener = UnixListener::bind(&socket).unwrap();
        let client = Client::new(socket);

        let expected = format!("POST /channels/{id}/close HTTP/1.1\r\n");
        let accepted = serde_json::json!({
            "channel_id": id.to_string(),
            "counterparty": "02".repeat(33),
            "requested_mode": "force",
        })
        .to_string();
        let server = tokio::spawn(async move {
            let problem = serde_json::json!({
                "type": PROBLEM_CHANNEL_ALREADY_CLOSING, "title": "t", "status": 409,
                "detail": "d", "causes": []
            })
            .to_string();
            for (status, kind, body, mode) in [
                ("200 OK", "application/json", accepted, "force"),
                (
                    "409 Conflict",
                    "application/problem+json",
                    problem,
                    "cooperative",
                ),
            ] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let request = read_http_request(&mut stream).await;
                assert!(request.starts_with(&expected), "{request}");
                assert!(
                    request.ends_with(&format!(r#"{{"mode":"{mode}"}}"#)),
                    "{request}"
                );
                let response = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: {kind}\r\ncontent-length: {}\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });

        let accepted = client.close_channel(&id, CloseMode::Force).await.unwrap();
        assert_eq!(
            accepted,
            CloseAccepted {
                channel_id: id.clone(),
                counterparty: "02".repeat(33),
                requested_mode: CloseMode::Force,
            }
        );
        let refused = client
            .close_channel(&id, CloseMode::Cooperative)
            .await
            .unwrap_err();
        assert!(refused.already_closing(), "{refused:?}");
        server.await.unwrap();
    }
}
