//! Spec 01, The web bridge: the shell of `tender web`. It listens on 127.0.0.1, prints codes,
//! admits each request through the pure core, forwards what it admits to the daemon's socket,
//! and signs what the core says to sign.

use std::collections::HashMap;
use std::convert::Infallible;
use std::error::Error;
use std::fmt::Display;
use std::future::Future;
use std::io::{self, BufRead, Write};
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use http::header::{
    ACCEPT, ALLOW, CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, HOST, HeaderName,
    HeaderValue, LOCATION, REFERRER_POLICY, WWW_AUTHENTICATE, X_CONTENT_TYPE_OPTIONS,
    X_FRAME_OPTIONS,
};
use http::{Method, Request, Response, StatusCode};
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt, Full, LengthLimitError, Limited, StreamBody};
use hyper::body::{Body, Bytes, Incoming};
use hyper::client::conn::http1 as client;
use hyper::server::conn::http1 as server;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::net::{TcpListener, TcpStream, UnixStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch};
use tokio::task::JoinSet;

use crate::admit::{
    Admission, Asset, Config, MAC, MAX_BODY, Port, PortError, Refusal, Route, Signing, admit,
    bridge_location, exchange_id,
};
use crate::credential::{
    Closed, Code, Credentials, Exchanged, Fresh, NotOpened, SecretBody, SessionNumber,
};
use crate::mac::{Mac, Nonce, sign};

/// The largest answer of the daemon the bridge returns, in bytes.
pub const MAX_ANSWER: usize = 1024 * 1024;

/// The most connections the bridge serves at once; past it, a connection is answered `503`.
pub const MAX_CONNECTIONS: usize = 64;

/// The most event streams the bridge relays at once; past it, a stream is answered `503`.
pub const MAX_STREAMS: usize = 16;

/// How long a request's head, and then its body, may take to arrive; 150 ms in this crate's tests.
pub const READ_TIMEOUT: Duration = if cfg!(test) {
    Duration::from_millis(150)
} else {
    Duration::from_secs(30)
};

const CONTENT_SECURITY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; \
     img-src 'self'; connect-src 'self'; base-uri 'none'; form-action 'none'; \
     frame-ancestors 'none'";
const OPENER_POLICY: HeaderName = HeaderName::from_static("cross-origin-opener-policy");
const RESOURCE_POLICY: HeaderName = HeaderName::from_static("cross-origin-resource-policy");
const JSON: &str = "application/json";
const PROBLEM: &str = "application/problem+json";
const EVENT_STREAM: &str = "text/event-stream";

/// How long the bridge waits after an accept fails before it accepts again.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);

type Answer = Response<UnsyncBoxBody<Bytes, hyper::Error>>;
type BoxError = Box<dyn Error + Send + Sync>;

/// What `tender web` serves: its port, the daemon's socket, the page's files, and whether a
/// session may send.
#[derive(Debug)]
pub struct Options {
    pub allow_send: bool,
    pub port: Port,
    pub socket: PathBuf,
    pub assets: &'static [Asset],
}

/// The terminal `tender web` runs in: Enter on `stdin` prints a new code on `stdout`, and
/// `stderr` takes every other line.
pub struct Terminal<I, O, E> {
    pub stdin: I,
    pub stdout: O,
    pub stderr: E,
}

#[derive(Debug, thiserror::Error)]
pub enum StartError {
    #[error("listening on 127.0.0.1:{port}")]
    Bind {
        port: u16,
        #[source]
        source: io::Error,
    },
    #[error("reading the address tender web listens on")]
    LocalAddr(#[source] io::Error),
    #[error("checking the port tender web listens on")]
    Port(#[source] PortError),
}

/// A failure while answering one request, for stderr; it names the request by its method and
/// its path without the query, which holds a ticket.
#[derive(Debug, thiserror::Error)]
enum RequestError {
    #[error("reading the daemon's answer to {method} {path}")]
    Answer {
        method: Method,
        path: String,
        #[source]
        source: BoxError,
    },
    #[error("the daemon's answer to {method} {path} is over {MAX_ANSWER} bytes")]
    AnswerTooLarge { method: Method, path: String },
    #[error("reading the body of {method} {path}")]
    Body {
        method: Method,
        path: String,
        #[source]
        source: BoxError,
    },
    #[error("the body of {method} {path} was not whole within {} s", READ_TIMEOUT.as_secs())]
    BodyTimeout { method: Method, path: String },
    #[error("building the daemon's request for {method} {path}")]
    Build {
        method: Method,
        path: String,
        #[source]
        source: http::Error,
    },
    #[error("connecting to the daemon at {socket} for {method} {path}")]
    Connect {
        method: Method,
        path: String,
        socket: String,
        #[source]
        source: io::Error,
    },
    #[error("the daemon answered {method} {path} with {status}, which ends no request")]
    Informational {
        method: Method,
        path: String,
        status: StatusCode,
    },
    #[error("drawing random bytes for {what}")]
    Random {
        what: &'static str,
        #[source]
        source: getrandom::Error,
    },
    #[error("sending {method} {path} to the daemon")]
    Send {
        method: Method,
        path: String,
        #[source]
        source: hyper::Error,
    },
}

/// A failure of the bridge itself, outside any one request, for stderr.
#[derive(Debug, thiserror::Error)]
enum RunError {
    #[error("accepting a connection; said again only after one is accepted")]
    Accept(#[source] io::Error),
    #[error("serving a connection: its task panicked")]
    Panicked,
    #[error("reading Enter from stdin; Enter prints no more codes")]
    Read(#[source] io::Error),
    #[error("writing a code to stdout; Enter prints no more codes")]
    Write(#[source] io::Error),
}

/// A line a client without a credential could make the bridge print at will, said once a run.
#[derive(Clone, Copy, Debug)]
enum Once {
    Connections,
    Exchange,
    Streams,
}

/// Which [`Once`] lines this run has said.
#[derive(Default)]
struct Said {
    connections: AtomicBool,
    exchange: AtomicBool,
    streams: AtomicBool,
}

impl Said {
    /// Whether `line` is said now: only the first time.
    fn first(&self, line: Once) -> bool {
        let said = match line {
            Once::Connections => &self.connections,
            Once::Exchange => &self.exchange,
            Once::Streams => &self.streams,
        };
        !said.swap(true, Ordering::Relaxed)
    }
}

/// An answer of the bridge's own, beside the core's refusals.
#[derive(Clone, Debug, Eq, PartialEq)]
enum Problem {
    /// The page's request body was not whole within [`READ_TIMEOUT`].
    BodyTimeout,
    /// The page's request body could not be read.
    BodyUnreadable,
    /// The request reached the daemon, which may have acted on it, and no whole answer came
    /// back.
    DaemonFailed,
    /// The daemon's socket could not be reached; nothing was sent.
    DaemonUnreachable {
        socket: String,
    },
    /// The bridge failed on its own side of the request.
    Internal,
    ResponseTooLarge,
    TooManyConnections,
    TooManyStreams,
}

impl Problem {
    fn status(&self) -> StatusCode {
        match self {
            Self::BodyTimeout => StatusCode::REQUEST_TIMEOUT,
            Self::BodyUnreadable => StatusCode::BAD_REQUEST,
            Self::DaemonFailed | Self::DaemonUnreachable { .. } | Self::ResponseTooLarge => {
                StatusCode::BAD_GATEWAY
            }
            Self::Internal => StatusCode::INTERNAL_SERVER_ERROR,
            Self::TooManyConnections | Self::TooManyStreams => StatusCode::SERVICE_UNAVAILABLE,
        }
    }

    fn json(&self) -> serde_json::Value {
        let (kind, title, detail) = match self {
            Self::BodyTimeout => (
                "/problems/web-body-timeout",
                "Body too slow",
                format!(
                    "The request's body was not whole within {} s.",
                    READ_TIMEOUT.as_secs()
                ),
            ),
            Self::BodyUnreadable => (
                "/problems/web-body-unreadable",
                "Body unreadable",
                "The request's body ended before it was whole.".to_string(),
            ),
            Self::DaemonFailed => (
                "/problems/web-daemon-failed",
                "The daemon failed",
                "The request reached tenderd, which may have acted on it, and no whole answer \
                 came back."
                    .to_string(),
            ),
            Self::DaemonUnreachable { socket } => (
                "/problems/web-daemon-unreachable",
                "The daemon is unreachable",
                format!("Nothing was sent: tenderd is not answering at {socket}."),
            ),
            Self::Internal => (
                "/problems/web-internal",
                "The bridge failed",
                "The bridge failed on its own side of this request.".to_string(),
            ),
            Self::ResponseTooLarge => (
                "/problems/web-response-too-large",
                "Response too large",
                format!(
                    "tenderd's answer is over {MAX_ANSWER} bytes, which the bridge does not return."
                ),
            ),
            Self::TooManyConnections => (
                "/problems/web-too-many-connections",
                "Too many connections",
                format!("The bridge serves at most {MAX_CONNECTIONS} connections at once."),
            ),
            Self::TooManyStreams => (
                "/problems/web-too-many-streams",
                "Too many event streams",
                format!("The bridge relays at most {MAX_STREAMS} event streams at once."),
            ),
        };
        let mut json = problem_json(kind, title, self.status(), &detail);
        if let (Self::DaemonUnreachable { socket }, serde_json::Value::Object(fields)) =
            (self, &mut json)
        {
            fields.insert("socket".to_string(), socket.clone().into());
        }
        json
    }
}

fn problem_json(kind: &str, title: &str, status: StatusCode, detail: &str) -> serde_json::Value {
    serde_json::json!({
        "type": kind,
        "title": title,
        "status": status.as_u16(),
        "detail": detail,
        "causes": [],
    })
}

/// The ends of the event streams of each session, so that closing a session ends them.
#[derive(Default)]
struct Streams(HashMap<SessionNumber, watch::Sender<bool>>);

/// What every request shares.
struct State<E> {
    config: Config,
    socket: PathBuf,
    credentials: Mutex<Credentials>,
    streams: Mutex<Streams>,
    /// One permit per event stream relayed, [`MAX_STREAMS`] in all.
    relaying: Arc<Semaphore>,
    said: Said,
    stderr: Mutex<E>,
}

/// Locks `mutex`, poisoned or not; held across an await or while taking another, it could deadlock.
fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn fresh(what: &'static str) -> Result<Fresh, RequestError> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).map_err(|source| RequestError::Random { what, source })?;
    Ok(Fresh(bytes))
}

/// The error and each of its causes, outermost first, on one line.
fn chain(error: &dyn Error) -> String {
    std::iter::successors(Some(error), |&error| error.source())
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(": ")
}

impl<E: Write> State<E> {
    fn note(&self, line: impl Display) {
        let mut stderr = locked(&self.stderr);
        // A failure to write stderr has nowhere else to be said.
        let _ = writeln!(stderr, "{line}");
    }

    fn failed(&self, error: &dyn Error) {
        self.note(format_args!("error: {}", chain(error)));
    }

    /// Says `line` the first time this run, and never again.
    fn once(&self, which: Once, line: impl Display) {
        if self.said.first(which) {
            self.note(line);
        }
    }

    /// Ends the event streams of `session`.
    fn end_streams(&self, session: SessionNumber) {
        if let Some(end) = locked(&self.streams).0.remove(&session) {
            end.send_replace(true);
        }
    }
}

fn full(body: impl Into<Bytes>) -> UnsyncBoxBody<Bytes, hyper::Error> {
    Full::new(body.into())
        .map_err(|never: Infallible| match never {})
        .boxed_unsync()
}

/// The MAC of an answer as a header; `None` would mean a MAC that is not hex.
fn mac_header(mac: Mac) -> Option<HeaderValue> {
    HeaderValue::try_from(mac.to_string()).ok()
}

/// The key and nonce an answer is signed with: a link's code for the exchange, else the
/// session's.
#[derive(Clone, Copy)]
enum SignedBy<'a> {
    Code(&'a Code, &'a Nonce),
    Session(&'a Signing),
}

impl SignedBy<'_> {
    fn mac(self, status: StatusCode, body: &[u8]) -> Mac {
        match self {
            Self::Code(code, nonce) => sign(code, nonce, status, body),
            Self::Session(signing) => sign(&signing.key, &signing.nonce, status, body),
        }
    }
}

/// An answer of `status` with `body` of `content_type`, signed when `signing` says so; one
/// whose MAC cannot be written is not sent, and an unsigned `500` goes in its place.
fn answer(
    status: StatusCode,
    content_type: &'static str,
    body: Vec<u8>,
    signing: Option<SignedBy<'_>>,
) -> Answer {
    let mac = match signing.map(|signing| mac_header(signing.mac(status, &body))) {
        None => None,
        Some(None) => return problem(&Problem::Internal, None),
        Some(Some(mac)) => Some(mac),
    };
    let mut response = Response::new(full(body));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    if let Some(mac) = mac {
        headers.insert(MAC, mac);
    }
    response
}

fn refused(refusal: Refusal, signing: Option<SignedBy<'_>>) -> Answer {
    let body = problem_json(
        refusal.problem_type(),
        refusal.title(),
        refusal.status(),
        refusal.detail(),
    )
    .to_string()
    .into_bytes();
    let mut response = answer(refusal.status(), PROBLEM, body, signing);
    let headers = response.headers_mut();
    if let Some(allow) = refusal.allow() {
        headers.insert(ALLOW, HeaderValue::from_static(allow));
    }
    if let Some(challenge) = refusal.challenge() {
        headers.insert(WWW_AUTHENTICATE, HeaderValue::from_static(challenge));
    }
    response
}

fn problem(problem: &Problem, signing: Option<SignedBy<'_>>) -> Answer {
    answer(
        problem.status(),
        PROBLEM,
        problem.json().to_string().into_bytes(),
        signing,
    )
}

/// Adds the headers every answer of the bridge carries (spec 01, The web bridge).
fn secured(mut response: Answer) -> Answer {
    response.headers_mut().extend(
        [
            (CONTENT_SECURITY_POLICY, CONTENT_SECURITY),
            (X_FRAME_OPTIONS, "DENY"),
            (X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (REFERRER_POLICY, "no-referrer"),
            (CACHE_CONTROL, "no-store"),
            (OPENER_POLICY, "same-origin"),
            (RESOURCE_POLICY, "same-origin"),
        ]
        .map(|(name, value)| (name, HeaderValue::from_static(value))),
    );
    response
}

/// The bytes of the `503` a connection past [`MAX_CONNECTIONS`] gets, with every header an
/// answer of the bridge carries.
fn too_many_connections() -> Vec<u8> {
    let problem = Problem::TooManyConnections;
    let body = problem.json().to_string();
    let head = secured(answer(problem.status(), PROBLEM, Vec::new(), None));
    let fields = head
        .headers()
        .iter()
        .flat_map(|(name, value)| [name.as_str().as_bytes(), b": ", value.as_bytes(), b"\r\n"]);
    format!(
        "HTTP/1.1 {}\r\nconnection: close\r\ncontent-length: {}\r\n",
        problem.status(),
        body.len()
    )
    .into_bytes()
    .into_iter()
    .chain(fields.flatten().copied())
    .chain(*b"\r\n")
    .chain(body.into_bytes())
    .collect()
}

/// Why a body was not read whole.
enum Unread {
    Broken(BoxError),
    TooLarge,
}

/// Why the page's body was not read whole.
enum PageUnread {
    TimedOut,
    Unread(Unread),
}

/// The whole of `body`, at most `limit` bytes.
async fn read_limited<B>(body: B, limit: usize) -> Result<Bytes, Unread>
where
    B: Body<Data = Bytes>,
    B::Error: Into<BoxError>,
{
    match Limited::new(body, limit).collect().await {
        Ok(collected) => Ok(collected.to_bytes()),
        Err(error) if error.is::<LengthLimitError>() => Err(Unread::TooLarge),
        Err(error) => Err(Unread::Broken(error)),
    }
}

/// The whole of the page's `body`, at most [`MAX_BODY`] bytes within [`READ_TIMEOUT`].
async fn read_page_body<B>(body: B) -> Result<Bytes, PageUnread>
where
    B: Body<Data = Bytes>,
    B::Error: Into<BoxError>,
{
    match tokio::time::timeout(READ_TIMEOUT, read_limited(body, MAX_BODY)).await {
        Ok(read) => read.map_err(PageUnread::Unread),
        Err(_elapsed) => Err(PageUnread::TimedOut),
    }
}

/// What a page's body that was not read whole is answered with.
enum BodyFailure {
    Failed(RequestError, Problem),
    Refused(Refusal),
}

fn body_failure(unread: PageUnread, method: &Method, path: &str) -> BodyFailure {
    let (method, path) = (method.clone(), path.to_string());
    match unread {
        PageUnread::TimedOut => BodyFailure::Failed(
            RequestError::BodyTimeout { method, path },
            Problem::BodyTimeout,
        ),
        PageUnread::Unread(Unread::Broken(source)) => BodyFailure::Failed(
            RequestError::Body {
                method,
                path,
                source,
            },
            Problem::BodyUnreadable,
        ),
        PageUnread::Unread(Unread::TooLarge) => BodyFailure::Refused(Refusal::TooLarge),
    }
}

/// Why a request to the daemon gave no answer.
enum Unanswered {
    Build(http::Error),
    /// The request may have been sent.
    Failed(hyper::Error),
    /// Nothing was sent.
    Unreachable(io::Error),
}

/// Sends one request to the daemon on a connection of its own, as the CLI does.
async fn dial(
    socket: &PathBuf,
    method: Method,
    path: &str,
    accept: &'static str,
    body: Option<Bytes>,
) -> Result<Response<Incoming>, Unanswered> {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(HOST, "tenderd")
        .header(ACCEPT, accept);
    let request = match body {
        None => request.body(full(Bytes::new())),
        Some(body) => request.header(CONTENT_TYPE, JSON).body(full(body)),
    }
    .map_err(Unanswered::Build)?;
    let stream = UnixStream::connect(socket)
        .await
        .map_err(Unanswered::Unreachable)?;
    let (mut sender, connection) = client::handshake(TokioIo::new(stream))
        .await
        .map_err(Unanswered::Failed)?;
    tokio::spawn(connection);
    sender
        .send_request(request)
        .await
        .map_err(Unanswered::Failed)
}

/// What is left to do for a request once the core has admitted it.
enum Work {
    Answer(Answer),
    Exchange(Nonce),
    Forward(Route, Signing),
    Stream(SessionNumber),
    Ticket(Result<Option<SecretBody>, RequestError>, Signing),
}

/// Answers `request`: every answer is the core's admission carried out.
async fn handle<E, B>(state: Arc<State<E>>, request: Request<B>) -> Answer
where
    E: Write + Send + 'static,
    B: Body<Data = Bytes>,
    B::Error: Into<BoxError>,
{
    let (head, body) = request.into_parts();
    let method = head.method.clone();
    let path = head.uri.path().to_string();
    let work = {
        let mut credentials = locked(&state.credentials);
        let now = Instant::now();
        match admit(&head, &mut credentials, &state.config, now) {
            Admission::Exchange { nonce } => Work::Exchange(nonce),
            Admission::Forward { route, signing } => Work::Forward(route, signing),
            Admission::Refuse { refusal, signing } => {
                Work::Answer(refused(refusal, signing.as_ref().map(SignedBy::Session)))
            }
            Admission::Serve(asset) => Work::Answer(served(asset)),
            Admission::Stream { session } => Work::Stream(session),
            Admission::Ticket { session, signing } => Work::Ticket(
                fresh("an event ticket").map(|ticket| credentials.ticket(session, now, ticket)),
                signing,
            ),
        }
    };
    let response = match work {
        Work::Answer(answer) => answer,
        Work::Exchange(nonce) => exchange(&state, &method, &path, &nonce, body).await,
        Work::Forward(route, signing) => {
            forward(&state, &method, &path, route, &signing, body).await
        }
        Work::Stream(session) => stream(&state, &method, &path, session).await,
        Work::Ticket(Err(error), signing) => {
            state.failed(&error);
            problem(&Problem::Internal, Some(SignedBy::Session(&signing)))
        }
        // Unreachable: `admit` found the session open under this guard at this `now`.
        Work::Ticket(Ok(None), _) => refused(Refusal::Unauthorized, None),
        Work::Ticket(Ok(Some(body)), signing) => answer(
            StatusCode::OK,
            JSON,
            body.as_bytes().to_vec(),
            Some(SignedBy::Session(&signing)),
        ),
    };
    secured(response)
}

fn served(asset: &Asset) -> Answer {
    let mut response = Response::new(full(asset.body));
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static(asset.content_type));
    response
}

async fn exchange<E, B>(
    state: &State<E>,
    method: &Method,
    path: &str,
    nonce: &Nonce,
    body: B,
) -> Answer
where
    E: Write,
    B: Body<Data = Bytes>,
    B::Error: Into<BoxError>,
{
    let body = match read_page_body(body).await {
        Ok(body) => body,
        Err(unread) => {
            return match body_failure(unread, method, path) {
                BodyFailure::Failed(error, answer) => {
                    state.once(
                        Once::Exchange,
                        format_args!(
                            "error: {}; later failures of an exchange's body are not said",
                            chain(&error)
                        ),
                    );
                    problem(&answer, None)
                }
                BodyFailure::Refused(refusal) => refused(refusal, None),
            };
        }
    };
    let id = match exchange_id(&body) {
        Ok(id) => id,
        Err(refusal) => return refused(refusal, None),
    };
    let (token, key) = match fresh("a session token")
        .and_then(|token| fresh("a session key").map(|key| (token, key)))
    {
        Ok(drawn) => drawn,
        Err(error) => {
            state.failed(&error);
            return problem(&Problem::Internal, None);
        }
    };
    let exchanged =
        locked(&state.credentials).exchange(&state.config, &id, Instant::now(), token, key);
    match exchanged {
        Exchanged::Opened { code, body, notice } => {
            state.note(notice);
            answer(
                StatusCode::OK,
                JSON,
                body.as_bytes().to_vec(),
                Some(SignedBy::Code(&code, nonce)),
            )
        }
        Exchanged::Refused(not_opened) => {
            let refusal = not_opened.refusal();
            match not_opened {
                NotOpened::Unknown => refused(refusal, None),
                NotOpened::Used { code, closed } => {
                    if let Some(Closed { session, notice }) = closed {
                        state.end_streams(session);
                        state.note(notice);
                    }
                    refused(refusal, Some(SignedBy::Code(&code, nonce)))
                }
            }
        }
    }
}

async fn forward<E, B>(
    state: &State<E>,
    method: &Method,
    path: &str,
    route: Route,
    signing: &Signing,
    body: B,
) -> Answer
where
    E: Write,
    B: Body<Data = Bytes>,
    B::Error: Into<BoxError>,
{
    let signer = Some(SignedBy::Session(signing));
    let sent = if route.takes_body() {
        match read_page_body(body).await {
            Ok(body) => Some(body),
            Err(unread) => {
                return match body_failure(unread, method, path) {
                    BodyFailure::Failed(error, answer) => {
                        state.failed(&error);
                        problem(&answer, signer)
                    }
                    BodyFailure::Refused(refusal) => refused(refusal, signer),
                };
            }
        }
    } else {
        None
    };
    let daemon = match dial(
        &state.socket,
        route.method(),
        &route.daemon_path(),
        JSON,
        sent,
    )
    .await
    {
        Ok(daemon) => daemon,
        Err(unanswered) => return unanswered_problem(state, method, path, unanswered, signer),
    };
    let (head, body) = daemon.into_parts();
    if head.status.is_informational() {
        state.failed(&RequestError::Informational {
            method: method.clone(),
            path: path.to_string(),
            status: head.status,
        });
        return problem(&Problem::DaemonFailed, signer);
    }
    let body = match read_limited(body, MAX_ANSWER).await {
        Ok(body) => body,
        Err(Unread::Broken(source)) => {
            state.failed(&RequestError::Answer {
                method: method.clone(),
                path: path.to_string(),
                source,
            });
            return problem(&Problem::DaemonFailed, signer);
        }
        Err(Unread::TooLarge) => {
            state.failed(&RequestError::AnswerTooLarge {
                method: method.clone(),
                path: path.to_string(),
            });
            return problem(&Problem::ResponseTooLarge, signer);
        }
    };
    let Some(mac) = mac_header(SignedBy::Session(signing).mac(head.status, &body)) else {
        return problem(&Problem::Internal, None);
    };
    let mut response = Response::new(full(body));
    *response.status_mut() = head.status;
    let headers = response.headers_mut();
    if let Some(content_type) = head.headers.get(CONTENT_TYPE) {
        headers.insert(CONTENT_TYPE, content_type.clone());
    }
    if let Some(location) = head
        .headers
        .get(LOCATION)
        .and_then(|location| location.to_str().ok())
        .and_then(bridge_location)
        .and_then(|location| HeaderValue::try_from(location).ok())
    {
        headers.insert(LOCATION, location);
    }
    headers.insert(MAC, mac);
    response
}

fn unanswered_problem<E: Write>(
    state: &State<E>,
    method: &Method,
    path: &str,
    unanswered: Unanswered,
    signer: Option<SignedBy<'_>>,
) -> Answer {
    let socket = state.socket.display().to_string();
    let (error, answer) = match unanswered {
        Unanswered::Build(source) => (
            RequestError::Build {
                method: method.clone(),
                path: path.to_string(),
                source,
            },
            Problem::Internal,
        ),
        Unanswered::Failed(source) => (
            RequestError::Send {
                method: method.clone(),
                path: path.to_string(),
                source,
            },
            Problem::DaemonFailed,
        ),
        Unanswered::Unreachable(source) => (
            RequestError::Connect {
                method: method.clone(),
                path: path.to_string(),
                socket: socket.clone(),
                source,
            },
            Problem::DaemonUnreachable { socket },
        ),
    };
    state.failed(&error);
    problem(&answer, signer)
}

/// A stream being relayed: the daemon's body, its permit, and the end of its session.
struct Relay<E> {
    body: Incoming,
    _permit: OwnedSemaphorePermit,
    ended: watch::Receiver<bool>,
    state: Arc<State<E>>,
    method: Method,
    path: String,
}

/// The event stream of `session`, relayed once the daemon has answered its head.
async fn stream<E: Write + Send + 'static>(
    state: &Arc<State<E>>,
    method: &Method,
    path: &str,
    session: SessionNumber,
) -> Answer {
    let ended = locked(&state.streams)
        .0
        .entry(session)
        .or_insert_with(|| watch::channel(false).0)
        .subscribe();
    // Registered before the check, so a close after it ends this stream (`Admission::Stream`).
    if !locked(&state.credentials).is_open(session) {
        return refused(Refusal::Unauthorized, None);
    }
    let Ok(permit) = Arc::clone(&state.relaying).try_acquire_owned() else {
        state.once(
            Once::Streams,
            format_args!(
                "error: {MAX_STREAMS} event streams are open; later ones are refused, and not said"
            ),
        );
        return problem(&Problem::TooManyStreams, None);
    };
    let daemon = match dial(&state.socket, Method::GET, "/events", EVENT_STREAM, None).await {
        Ok(daemon) => daemon,
        Err(unanswered) => return unanswered_problem(state, method, path, unanswered, None),
    };
    let (head, body) = daemon.into_parts();
    if head.status.is_informational() {
        state.failed(&RequestError::Informational {
            method: method.clone(),
            path: path.to_string(),
            status: head.status,
        });
        return problem(&Problem::DaemonFailed, None);
    }
    let relay = Relay {
        body,
        _permit: permit,
        ended,
        state: Arc::clone(state),
        method: method.clone(),
        path: path.to_string(),
    };
    let frames = futures_util::stream::unfold(Some(relay), |relay| async move {
        let mut relay = relay?;
        // A daemon that fails mid-stream ends it as a whole, never dropping the connection.
        let frame = tokio::select! {
            biased;
            _ = relay.ended.wait_for(|ended| *ended) => None,
            frame = relay.body.frame() => Some(frame),
        }?;
        match frame {
            None => None,
            Some(Ok(frame)) => Some((Ok(frame), Some(relay))),
            Some(Err(source)) => {
                relay.state.failed(&RequestError::Answer {
                    method: relay.method,
                    path: relay.path,
                    source: Box::new(source),
                });
                None
            }
        }
    });
    let mut response = Response::new(UnsyncBoxBody::new(StreamBody::new(frames)));
    *response.status_mut() = head.status;
    if let Some(content_type) = head.headers.get(CONTENT_TYPE) {
        response
            .headers_mut()
            .insert(CONTENT_TYPE, content_type.clone());
    }
    response
}

/// Prints a new code under the page's address, or says why none was printed; whether stdout took it.
fn print_link<E: Write>(state: &State<E>, stdout: &mut impl Write) -> bool {
    let code = match fresh("a link code") {
        Ok(code) => code,
        Err(error) => {
            state.failed(&error);
            return true;
        }
    };
    let printed = locked(&state.credentials).print_link(&state.config, Instant::now(), code);
    match printed {
        Err(too_many) => {
            state.note(too_many.notice());
            true
        }
        Ok(printed) => {
            state.note(printed.notice);
            let lines = printed.lines(&state.config);
            match stdout
                .write_all(lines.as_bytes())
                .and_then(|()| stdout.flush())
            {
                Ok(()) => true,
                Err(error) => {
                    state.failed(&RunError::Write(error));
                    false
                }
            }
        }
    }
}

/// Reads Enter presses on a thread of its own, as a blocking read of the terminal would hold
/// up the runtime's end. A line's bytes do not matter; the thread ends at the input's end, on
/// its first error, which it sends, or once the receiver is closed.
fn presses(mut stdin: impl BufRead + Send + 'static) -> mpsc::Receiver<io::Result<()>> {
    let (enter, presses) = mpsc::channel(1);
    std::thread::spawn(move || {
        loop {
            let press = match stdin.skip_until(b'\n') {
                Ok(0) => return,
                Ok(_) => Ok(()),
                Err(error) => Err(error),
            };
            let failed = press.is_err();
            if enter.blocking_send(press).is_err() || failed {
                return;
            }
        }
    });
    presses
}

/// Serves the page and its API until `shutdown` resolves, then drops every connection and
/// returns without waiting on a client.
///
/// # Errors
///
/// The port cannot be listened on.
pub async fn serve<I, O, E>(
    options: Options,
    terminal: Terminal<I, O, E>,
    shutdown: impl Future<Output = ()>,
) -> Result<(), StartError>
where
    I: BufRead + Send + 'static,
    O: Write,
    E: Write + Send + 'static,
{
    let port = options.port.get();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))
        .await
        .map_err(|source| StartError::Bind { port, source })?;
    let address = listener.local_addr().map_err(StartError::LocalAddr)?;
    let config = Config::new(address.port(), options.allow_send, options.assets)
        .map_err(StartError::Port)?;
    let state = Arc::new(State {
        config,
        socket: options.socket,
        credentials: Mutex::new(Credentials::new()),
        streams: Mutex::new(Streams::default()),
        relaying: Arc::new(Semaphore::new(MAX_STREAMS)),
        said: Said::default(),
        stderr: Mutex::new(terminal.stderr),
    });
    let serving = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let refusal = too_many_connections();
    let mut stdout = terminal.stdout;
    let mut presses = presses(terminal.stdin);
    if options.allow_send {
        state.note(
            "--allow-send: a code printed here opens a session that can send from the wallet \
             or close its channel",
        );
    }
    let mut reading = print_link(&state, &mut stdout);
    let mut accept_failing = false;
    let mut connections = JoinSet::new();
    let mut shutdown = std::pin::pin!(shutdown);
    loop {
        if !reading {
            presses.close();
        }
        tokio::select! {
            () = &mut shutdown => break,
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    accept_failing = false;
                    if let Ok(permit) = Arc::clone(&serving).try_acquire_owned() {
                        connections.spawn(connection(stream, Arc::clone(&state), permit));
                    } else {
                        state.once(Once::Connections, format_args!(
                            "error: {MAX_CONNECTIONS} connections are open; later ones are \
                             refused, and not said"
                        ));
                        refuse(&stream, &refusal);
                    }
                }
                Err(error) => {
                    if !accept_failing {
                        state.failed(&RunError::Accept(error));
                    }
                    accept_failing = true;
                    tokio::time::sleep(ACCEPT_BACKOFF).await;
                }
            },
            press = presses.recv(), if reading => {
                reading = match press {
                    None => false,
                    Some(Ok(())) => print_link(&state, &mut stdout),
                    Some(Err(error)) => {
                        state.failed(&RunError::Read(error));
                        false
                    }
                };
            }
            Some(joined) = connections.join_next(), if !connections.is_empty() => {
                if joined.is_err_and(|error| error.is_panic()) {
                    state.failed(&RunError::Panicked);
                }
            }
        }
    }
    connections.abort_all();
    Ok(())
}

/// Answers a connection past [`MAX_CONNECTIONS`] without reading it, then drops it.
fn refuse(stream: &TcpStream, refusal: &[u8]) {
    // A fresh socket's send buffer takes the whole answer; a client that never reads loses it.
    let _ = stream.try_write(refusal);
}

async fn connection<E: Write + Send + 'static>(
    stream: TcpStream,
    state: Arc<State<E>>,
    _permit: OwnedSemaphorePermit,
) {
    let service = service_fn(move |request: Request<Incoming>| {
        let state = Arc::clone(&state);
        async move { Ok::<_, Infallible>(handle(state, request).await) }
    });
    // A connection that breaks or speaks no HTTP/1 is the client's to retry; no request log.
    let _ = server::Builder::new()
        // Without a timer hyper 1.12 drops its header read timeout (`common/time.rs`).
        .timer(TokioTimer::new())
        .header_read_timeout(READ_TIMEOUT)
        .serve_connection(TokioIo::new(stream), service)
        .await;
}

#[cfg(test)]
mod tests;
