//! Spec 01, The API: the CLI's client of the daemon, over its Unix socket.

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
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use tokio::net::UnixStream;
use wallet_core::sse::{Event, Parser, TooLong};

/// A Problem Details answer (RFC 9457), as the daemon writes one.
#[derive(Debug, Deserialize)]
pub struct Problem {
    pub title: String,
    pub detail: String,
    #[serde(default)]
    pub causes: Vec<String>,
    /// What kind of problem it is, as a path under `/problems`.
    #[serde(rename = "type")]
    pub kind: String,
    /// Its status, which the error names from the status line.
    #[serde(rename = "status", default)]
    _status: Option<Value>,
    /// The fields its type adds, such as the amounts a fee limit was checked with.
    #[serde(flatten)]
    pub extensions: Map<String, Value>,
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({}). {}", self.title, self.kind, self.detail)?;
        self.extensions
            .iter()
            .try_for_each(|(field, value)| match value {
                Value::String(text) => write!(f, "\n  {field}: {text}"),
                value => write!(f, "\n  {field}: {value}"),
            })?;
        self.causes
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
    #[error("connecting to the daemon at {socket}; is walletd running?")]
    Connect {
        socket: String,
        #[source]
        source: io::Error,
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
            Self::Answered { problem, .. } => problem.kind == "/problems/stopping",
            Self::AnsweredUnexplained { .. }
            | Self::Build { .. }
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
            .header(HOST, "walletd")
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

    pub async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T, ClientError> {
        Ok(self.call(Method::GET, path, None).await?.resource)
    }

    pub async fn post<T: DeserializeOwned>(
        &self,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<Answer<T>, ClientError> {
        self.call(Method::POST, path, Some(body.to_string())).await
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
    match serde_json::from_slice(body) {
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
            problem: Box::new(problem),
        },
    }
}

/// The daemon's events, as they arrive.
pub struct Events {
    body: Incoming,
    parser: Parser,
    ready: VecDeque<Event>,
}

impl Events {
    /// The next event; `None` once the daemon ends the stream.
    pub async fn next(&mut self) -> Result<Option<Event>, ClientError> {
        loop {
            if let Some(event) = self.ready.pop_front() {
                return Ok(Some(event));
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
        ClientError::Answered {
            method: Method::GET,
            path: "/events".to_string(),
            status: StatusCode::SERVICE_UNAVAILABLE,
            problem: serde_json::from_value(serde_json::json!({
                "type": kind, "title": "t", "detail": "d", "status": 503
            }))
            .unwrap(),
        }
    }

    fn connect(kind: io::ErrorKind) -> ClientError {
        ClientError::Connect {
            socket: "/run/walletd.sock".to_string(),
            source: kind.into(),
        }
    }

    #[test]
    fn a_stopping_daemon_is_away_and_one_whose_events_ended_is_not() {
        assert!(answered("/problems/stopping").unavailable());
        assert!(!answered("/problems/events-ended").unavailable());
    }

    #[test]
    fn a_socket_gone_or_refusing_is_away_and_one_forbidden_is_not() {
        assert!(connect(io::ErrorKind::NotFound).unavailable());
        assert!(connect(io::ErrorKind::ConnectionRefused).unavailable());
        assert!(!connect(io::ErrorKind::PermissionDenied).unavailable());
    }
}
