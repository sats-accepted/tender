//! Spec 01, The API: the CLI's client of the daemon, over its Unix socket. Wire types from
//! `tender_api` are constructed and converted at this boundary alone.

use std::collections::VecDeque;
use std::fmt;
use std::io;
use std::path::PathBuf;

use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::client::conn::http1;
use hyper::header::{ACCEPT, CONTENT_TYPE, HOST, LOCATION};
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tender_api::sse::{Event, Parser, TooLong};
use tender_api::{self as wire, MsatString, PROBLEM_STOPPING, ProblemDetails};
use tokio::net::UnixStream;

use crate::domain::{
    Address, Balance, Channel, EventError, InvalidResponse, Invoice, InvoiceRequest, Node, Payment,
    PaymentRequest, StreamEvent, parse_event,
};

/// RFC 9457 Problem Details as the CLI formats one.
#[derive(Debug)]
pub struct Problem(ProblemDetails);

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({}). {}", self.0.title, self.0.kind, self.0.detail)?;
        self.0
            .fields
            .iter()
            .try_for_each(|(field, value)| match value {
                Value::String(text) => write!(f, "\n  {field}: {text}"),
                value => write!(f, "\n  {field}: {value}"),
            })?;
        self.0
            .causes
            .iter()
            .try_for_each(|cause| write!(f, "\n  because: {cause}"))
    }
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
    /// The daemon is not there to answer, or is stopping, so it may serve again: a request
    /// that cannot be sent or answered in full is one its daemon went away under.
    pub fn unavailable(&self) -> bool {
        match self {
            Self::Answered { problem, .. } => problem.0.kind == PROBLEM_STOPPING,
            Self::AnsweredUnexplained { .. }
            | Self::Build { .. }
            | Self::Encode { .. }
            | Self::Event(_)
            | Self::Invalid { .. }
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
        let location = response
            .headers()
            .get(LOCATION)
            .and_then(|location| location.to_str().ok())
            .map(str::to_string);
        let bytes = body_of(response, &method, path).await?;
        if !status.is_success() {
            return Err(refused(method, path, status, &bytes));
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

    pub async fn create_invoice(
        &self,
        request: &InvoiceRequest,
    ) -> Result<Answer<Invoice>, ClientError> {
        let path = "/invoices";
        let body = wire::NewInvoice {
            amount_msat: MsatString(request.amount),
            description: request.description.clone(),
            expiry_secs: request.expiry_secs,
        };
        let answer: Answer<wire::Invoice> = self.post_wire(path, &body).await?;
        let resource = Invoice::try_from(answer.resource)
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

    pub async fn create_payment(
        &self,
        request: &PaymentRequest,
    ) -> Result<Answer<Payment>, ClientError> {
        let path = "/payments";
        let body = wire::NewPayment {
            bolt11: request.bolt11.clone(),
            amount_msat: request.amount.map(MsatString),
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

    /// The daemon's event stream, from now on.
    pub async fn events(&self) -> Result<Events, ClientError> {
        let path = "/events";
        let response = self
            .send(Method::GET, path, None, "text/event-stream")
            .await?;
        let status = response.status();
        if !status.is_success() {
            let bytes = body_of(response, &Method::GET, path).await?;
            return Err(refused(Method::GET, path, status, &bytes));
        }
        Ok(Events {
            body: response.into_body(),
            parser: Parser::default(),
            ready: VecDeque::new(),
        })
    }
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

/// The error a failed answer is: its problem, or its status and body where it holds none.
fn refused(method: Method, path: &str, status: StatusCode, body: &[u8]) -> ClientError {
    match serde_json::from_slice::<ProblemDetails>(body) {
        Err(_) => ClientError::AnsweredUnexplained {
            method,
            path: path.to_string(),
            status,
            body: String::from_utf8_lossy(body).into_owned(),
        },
        Ok(problem) => ClientError::Answered {
            method,
            path: path.to_string(),
            status,
            problem: Box::new(Problem(problem)),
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

#[cfg(test)]
mod tests {
    use super::*;

    fn answered(kind: &str) -> ClientError {
        let problem: ProblemDetails = serde_json::from_value(serde_json::json!({
            "type": kind, "title": "t", "detail": "d", "status": 503, "causes": []
        }))
        .unwrap();
        ClientError::Answered {
            method: Method::GET,
            path: "/events".to_string(),
            status: StatusCode::SERVICE_UNAVAILABLE,
            problem: Box::new(Problem(problem)),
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
}
