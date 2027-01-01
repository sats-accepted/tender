//! Spec 01, The web bridge: the shell, against a fake daemon on a Unix socket, through its
//! handler and over real sockets.

use std::io::{self, Read};
use std::pin::Pin;
use std::sync::mpsc as std_mpsc;
use std::task::{Context, Poll};

use http::HeaderMap;
use hyper::body::Frame;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UnixListener};
use tokio::sync::oneshot;

use super::*;
use crate::credential::{ResponseKey, Ticket, Token};

const NONCE_HEX: &str = "a0a1a2a3a4a5a6a7a8a9aaabacadaeaf";
const HASH: &str = "abababababababababababababababababababababababababababababababab";
const ASSETS: &[Asset] = &[
    Asset {
        path: "/",
        content_type: "text/html",
        body: b"<!doctype html>",
    },
    Asset {
        path: "/app.js",
        content_type: "text/javascript",
        body: b"export {};",
    },
];

/// A directory of a test's own under the system's temp dir, removed when dropped.
struct Dir(PathBuf);

impl Dir {
    fn new(test: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("tender-web-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn socket(&self) -> PathBuf {
        self.0.join("tenderd.sock")
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A writer whose bytes a test reads back.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Captured {
    fn text(&self) -> String {
        String::from_utf8(locked(&self.0).clone()).unwrap()
    }
}

impl Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        locked(&self.0).extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A request as the fake daemon saw it.
#[derive(Clone, Debug)]
struct Seen {
    method: Method,
    target: String,
    headers: HeaderMap,
    body: Bytes,
}

/// What a test feeds the fake daemon's stream: its next bytes, or an error that breaks it.
type Feed = mpsc::Sender<io::Result<Bytes>>;

/// A body fed by a channel, so a test can tell when its reader dropped it.
struct Channel(mpsc::Receiver<io::Result<Bytes>>);

impl Body for Channel {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<io::Result<Frame<Bytes>>>> {
        self.get_mut()
            .0
            .poll_recv(cx)
            .map(|bytes| bytes.map(|bytes| bytes.map(Frame::data)))
    }
}

/// A body that always errs, as a page's connection that breaks mid-body.
struct Snapped;

impl Body for Snapped {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<io::Result<Frame<Bytes>>>> {
        Poll::Ready(Some(Err(io::ErrorKind::ConnectionReset.into())))
    }
}

/// A body that never sends a byte, as a page that stalls mid-body.
struct Stalled;

impl Body for Stalled {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<io::Result<Frame<Bytes>>>> {
        Poll::Pending
    }
}

/// What the fake daemon answers.
enum Reply {
    /// Accepts the connection and closes it unanswered.
    Close,
    /// An event stream whose head waits for `head`, fed by the sender it hands `fed`.
    Events {
        head: oneshot::Receiver<()>,
        fed: oneshot::Sender<Feed>,
    },
    /// An event stream that never sends a byte.
    Forever,
    Json {
        status: StatusCode,
        location: Option<String>,
        body: Vec<u8>,
    },
}

struct Daemon {
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Daemon {
    /// A fake daemon on `socket` answering each request with what `reply` gives.
    fn start(socket: &PathBuf, reply: impl Fn(&Seen) -> Reply + Send + Sync + 'static) -> Self {
        let listener = UnixListener::bind(socket).unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let reply = Arc::new(reply);
        let recorded = Arc::clone(&seen);
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let (recorded, reply) = (Arc::clone(&recorded), Arc::clone(&reply));
                tokio::spawn(async move {
                    let service = service_fn(move |request: Request<Incoming>| {
                        let (recorded, reply) = (Arc::clone(&recorded), Arc::clone(&reply));
                        async move {
                            let (head, body) = request.into_parts();
                            let seen = Seen {
                                method: head.method,
                                target: head.uri.to_string(),
                                headers: head.headers,
                                body: body.collect().await.unwrap().to_bytes(),
                            };
                            locked(&recorded).push(seen.clone());
                            match reply(&seen) {
                                Reply::Close => Err("closed unanswered"),
                                Reply::Forever => {
                                    let mut response = Response::new(UnsyncBoxBody::new(Stalled));
                                    response.headers_mut().insert(
                                        CONTENT_TYPE,
                                        HeaderValue::from_static(EVENT_STREAM),
                                    );
                                    Ok(response)
                                }
                                Reply::Events { head, fed } => {
                                    let _ = head.await;
                                    let (feed, frames) = mpsc::channel(4);
                                    let _ = fed.send(feed);
                                    let mut response =
                                        Response::new(UnsyncBoxBody::new(Channel(frames)));
                                    response.headers_mut().insert(
                                        CONTENT_TYPE,
                                        HeaderValue::from_static(EVENT_STREAM),
                                    );
                                    Ok(response)
                                }
                                Reply::Json {
                                    status,
                                    location,
                                    body,
                                } => {
                                    let mut response = Response::new(
                                        Full::new(Bytes::from(body))
                                            .map_err(|never: Infallible| -> io::Error {
                                                match never {}
                                            })
                                            .boxed_unsync(),
                                    );
                                    *response.status_mut() = status;
                                    let headers = response.headers_mut();
                                    headers.insert(CONTENT_TYPE, HeaderValue::from_static(JSON));
                                    if let Some(location) = location {
                                        headers.insert(
                                            LOCATION,
                                            HeaderValue::try_from(location).unwrap(),
                                        );
                                    }
                                    Ok(response)
                                }
                            }
                        }
                    });
                    let _ = server::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        Self { seen }
    }

    fn seen(&self) -> Vec<Seen> {
        locked(&self.seen).clone()
    }
}

fn json(status: StatusCode, body: &str) -> Reply {
    Reply::Json {
        status,
        location: None,
        body: body.as_bytes().to_vec(),
    }
}

const PORT: u16 = 4321;

/// A bridge's state with one open session, of token `[3; 32]` and key `[4; 32]`, from link 1
/// of code `[1; 32]`.
fn state(socket: PathBuf) -> (Arc<State<Captured>>, Captured) {
    state_allowing(socket, false)
}

fn state_allowing(socket: PathBuf, allow_send: bool) -> (Arc<State<Captured>>, Captured) {
    let mut credentials = Credentials::new();
    let now = Instant::now();
    let printed = credentials
        .print_link(&config(), now, Fresh([1; 32]))
        .unwrap();
    let id = crate::credential::LinkId::from_hex(id_hex(PORT, [1; 32]).as_bytes()).unwrap();
    assert_eq!(printed.code, code());
    credentials.exchange(&config(), &id, now, Fresh([3; 32]), Fresh([4; 32]));
    let stderr = Captured::default();
    let state = Arc::new(State {
        config: Config::new(PORT, allow_send, ASSETS).unwrap(),
        socket,
        credentials: Mutex::new(credentials),
        streams: Mutex::new(Streams::default()),
        relaying: Arc::new(Semaphore::new(MAX_STREAMS)),
        said: Said::default(),
        stderr: Mutex::new(stderr.clone()),
    });
    (state, stderr)
}

fn config() -> Config {
    Config::new(PORT, false, ASSETS).unwrap()
}

fn token() -> Token {
    Token::new([3; 32])
}

fn key() -> ResponseKey {
    ResponseKey::new([4; 32])
}

fn code() -> Code {
    Code::new([1; 32])
}

fn nonce() -> Nonce {
    Nonce::from_hex(NONCE_HEX.as_bytes()).unwrap()
}

fn request(method: Method, target: &str) -> http::request::Builder {
    request_to(&format!("127.0.0.1:{PORT}"), method, target)
}

fn request_to(host: &str, method: Method, target: &str) -> http::request::Builder {
    let safe = method == Method::GET || method == Method::HEAD;
    let builder = Request::builder()
        .method(method)
        .uri(target)
        .header(HOST, host);
    if safe {
        builder
    } else {
        builder.header("origin", format!("http://{host}"))
    }
}

fn api(method: Method, target: &str) -> http::request::Builder {
    request(method, target)
        .header(
            "authorization",
            format!("Bearer {}", token().expose_hex_for_test()),
        )
        .header("tender-nonce", NONCE_HEX)
}

fn empty_body(builder: http::request::Builder) -> Request<Full<Bytes>> {
    builder.body(Full::new(Bytes::new())).unwrap()
}

async fn handled<B>(state: &Arc<State<Captured>>, request: Request<B>) -> (Answer, Bytes)
where
    B: Body<Data = Bytes>,
    B::Error: Into<BoxError>,
{
    let (head, body) = handle(Arc::clone(state), request).await.into_parts();
    let body = body.collect().await.unwrap().to_bytes();
    (Response::from_parts(head, full(body.clone())), body)
}

fn header<'a>(answer: &'a Answer, name: &str) -> Option<&'a str> {
    answer
        .headers()
        .get(name)
        .map(|value| value.to_str().unwrap())
}

fn problem_type(body: &Bytes) -> String {
    let json: serde_json::Value = serde_json::from_slice(body).unwrap();
    json["type"].as_str().unwrap().to_string()
}

/// Whether `answer` carries the MAC of its status and `body` under `signing`.
fn verifies(answer: &Answer, body: &Bytes, signing: SignedBy<'_>) -> bool {
    header(answer, "tender-mac") == Some(&signing.mac(answer.status(), body).to_string())
}

fn session() -> Signing {
    Signing {
        key: key(),
        nonce: nonce(),
    }
}

fn assert_secured(answer: &Answer) {
    for (name, value) in [
        ("content-security-policy", CONTENT_SECURITY),
        ("x-frame-options", "DENY"),
        ("x-content-type-options", "nosniff"),
        ("referrer-policy", "no-referrer"),
        ("cache-control", "no-store"),
        ("cross-origin-opener-policy", "same-origin"),
        ("cross-origin-resource-policy", "same-origin"),
    ] {
        assert_eq!(header(answer, name), Some(value), "{name}");
    }
    assert!(
        answer
            .headers()
            .keys()
            .all(|name| !name.as_str().starts_with("access-control-"))
    );
}

#[tokio::test]
async fn every_refusal_is_its_problem_with_its_headers_and_reaches_no_daemon() {
    let dir = Dir::new("refusals");
    let daemon = Daemon::start(&dir.socket(), |_| json(StatusCode::OK, "{}"));
    let (state, _) = state(dir.socket());
    let cases = [
        (
            empty_body(request_to("localhost:4321", Method::GET, "/")),
            StatusCode::FORBIDDEN,
            "/problems/web-wrong-host",
            false,
        ),
        (
            empty_body(request(Method::GET, "/api/node").header("tender-nonce", NONCE_HEX)),
            StatusCode::UNAUTHORIZED,
            "/problems/web-unauthorized",
            false,
        ),
        (
            empty_body(
                request(Method::GET, "/api/node")
                    .header(
                        "authorization",
                        format!("Bearer {}", token().expose_hex_for_test()),
                    )
                    .header("tender-nonce", NONCE_HEX.to_uppercase()),
            ),
            StatusCode::BAD_REQUEST,
            "/problems/web-bad-nonce",
            false,
        ),
        (
            empty_body(request(Method::OPTIONS, "/api/invoices")),
            StatusCode::METHOD_NOT_ALLOWED,
            "/problems/web-preflight",
            false,
        ),
        (
            empty_body(api(
                Method::GET,
                &format!("/api/invoices/{}", HASH.to_uppercase()),
            )),
            StatusCode::BAD_REQUEST,
            "/problems/web-bad-path",
            true,
        ),
        (
            empty_body(api(Method::POST, "/api/addresses").header("content-length", "1")),
            StatusCode::BAD_REQUEST,
            "/problems/web-unexpected-body",
            true,
        ),
    ];
    for (request, status, kind, signed) in cases {
        let (answer, body) = handled(&state, request).await;
        assert_eq!(answer.status(), status, "{kind}");
        assert_eq!(problem_type(&body), kind);
        assert_eq!(header(&answer, "content-type"), Some(PROBLEM));
        assert_eq!(
            header(&answer, "www-authenticate"),
            (status == StatusCode::UNAUTHORIZED).then_some(r#"Bearer realm="tender-web""#),
            "{kind}"
        );
        assert_eq!(header(&answer, "tender-mac").is_some(), signed, "{kind}");
        if signed {
            assert!(
                verifies(&answer, &body, SignedBy::Session(&session())),
                "{kind}"
            );
        }
        assert_secured(&answer);
    }
    let (preflight, _) = handled(
        &state,
        empty_body(request(Method::OPTIONS, "/api/invoices")),
    )
    .await;
    assert_eq!(header(&preflight, "allow"), Some("POST"));
    assert!(daemon.seen().is_empty());
}

#[tokio::test]
async fn a_page_file_is_served_with_its_type_and_every_header() {
    let dir = Dir::new("asset");
    let (state, _) = state(dir.socket());
    let (answer, body) = handled(&state, empty_body(request(Method::GET, "/app.js"))).await;
    assert_eq!(answer.status(), StatusCode::OK);
    assert_eq!(header(&answer, "content-type"), Some("text/javascript"));
    assert_eq!(&body[..], b"export {};");
    assert_eq!(header(&answer, "tender-mac"), None);
    assert_secured(&answer);
}

#[tokio::test]
async fn a_forwarded_request_carries_only_its_method_path_host_accept_and_body() {
    let dir = Dir::new("forwarded");
    let daemon = Daemon::start(&dir.socket(), |_| json(StatusCode::OK, "{}"));
    let (state, _) = state(dir.socket());
    handled(
        &state,
        empty_body(
            api(Method::GET, "/api/node")
                .header("sec-fetch-site", "same-origin")
                .header("accept-language", "en"),
        ),
    )
    .await;
    handled(&state, empty_body(api(Method::POST, "/api/addresses"))).await;
    handled(
        &state,
        api(Method::POST, "/api/invoices")
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from_static(br#"{"amount_msat":"1000"}"#)))
            .unwrap(),
    )
    .await;
    let seen = daemon.seen();
    let heads: Vec<(Method, &str)> = seen
        .iter()
        .map(|seen| (seen.method.clone(), seen.target.as_str()))
        .collect();
    assert_eq!(
        heads,
        [
            (Method::GET, "/node"),
            (Method::POST, "/addresses"),
            (Method::POST, "/invoices"),
        ]
    );
    for seen in &seen {
        let mut names: Vec<&str> = seen.headers.keys().map(HeaderName::as_str).collect();
        names.sort_unstable();
        let expected: &[&str] = match seen.target.as_str() {
            "/invoices" => &["accept", "content-length", "content-type", "host"],
            _ => &["accept", "host"],
        };
        assert_eq!(names, expected, "{}", seen.target);
        assert_eq!(seen.headers["host"], "tenderd");
        assert_eq!(seen.headers["accept"], JSON);
    }
    assert!(seen[1].body.is_empty());
    assert_eq!(&seen[2].body[..], br#"{"amount_msat":"1000"}"#);
    assert_eq!(seen[2].headers["content-type"], JSON);
}

#[tokio::test]
async fn a_forwarded_answer_keeps_its_status_type_and_body_signed_and_moves_its_location() {
    let dir = Dir::new("answer");
    let _daemon = Daemon::start(&dir.socket(), |seen| match seen.target.as_str() {
        "/invoices" => Reply::Json {
            status: StatusCode::CREATED,
            location: Some(format!("/invoices/{HASH}")),
            body: br#"{"bolt11":"lnbcrt1"}"#.to_vec(),
        },
        _ => Reply::Json {
            status: StatusCode::OK,
            location: Some("/onchain-payments/1".to_string()),
            body: br#"{"id":"02"}"#.to_vec(),
        },
    });
    let (state, _) = state(dir.socket());
    let (made, body) = handled(
        &state,
        api(Method::POST, "/api/invoices")
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from_static(b"{}")))
            .unwrap(),
    )
    .await;
    assert_eq!(made.status(), StatusCode::CREATED);
    assert_eq!(header(&made, "content-type"), Some(JSON));
    assert_eq!(&body[..], br#"{"bolt11":"lnbcrt1"}"#);
    assert_eq!(
        header(&made, "location"),
        Some(format!("/api/invoices/{HASH}").as_str())
    );
    assert!(verifies(&made, &body, SignedBy::Session(&session())));
    assert_secured(&made);
    let (node, body) = handled(&state, empty_body(api(Method::GET, "/api/node"))).await;
    assert_eq!(header(&node, "location"), None);
    assert!(verifies(&node, &body, SignedBy::Session(&session())));
}

#[tokio::test]
async fn an_onchain_preflight_is_forwarded_and_a_duplicates_location_is_moved_under_api() {
    let dir = Dir::new("onchain-preflight");
    let daemon = Daemon::start(&dir.socket(), |seen| {
        if seen.body.starts_with(br#"{"send_anyway":true"#) {
            json(StatusCode::OK, r#"{"source":"splice_out"}"#)
        } else {
            Reply::Json {
                status: StatusCode::CONFLICT,
                location: Some(format!("/onchain-payments/{HASH}")),
                body: br#"{"type":"/problems/onchain-payment-duplicate"}"#.to_vec(),
            }
        }
    });
    let (state, _) = state_allowing(dir.socket(), true);
    let preflight = async |body: &'static [u8]| {
        handled(
            &state,
            api(Method::POST, "/api/onchain-payments/preflight")
                .header("content-type", "application/json")
                .body(Full::new(Bytes::from_static(body)))
                .unwrap(),
        )
        .await
    };
    let (quoted, body) = preflight(br#"{"send_anyway":true}"#).await;
    assert_eq!(quoted.status(), StatusCode::OK);
    assert_eq!(&body[..], br#"{"source":"splice_out"}"#);
    assert!(verifies(&quoted, &body, SignedBy::Session(&session())));

    let (duplicate, body) = preflight(b"{}").await;
    assert_eq!(duplicate.status(), StatusCode::CONFLICT);
    assert_eq!(
        header(&duplicate, "location"),
        Some(format!("/api/onchain-payments/{HASH}").as_str())
    );
    assert!(verifies(&duplicate, &body, SignedBy::Session(&session())));
    let targets: Vec<_> = daemon.seen().into_iter().map(|seen| seen.target).collect();
    assert_eq!(targets, ["/onchain-payments/preflight"; 2]);
}

#[tokio::test]
async fn the_fee_estimates_and_tier_preflight_exist_only_with_allow_send() {
    let dir = Dir::new("fee-tiers");
    let daemon = Daemon::start(&dir.socket(), |_| json(StatusCode::OK, "{}"));
    let requests = || {
        [
            empty_body(api(Method::GET, "/api/onchain-fee-estimates")),
            api(Method::POST, "/api/onchain-payments/preflight-tiers")
                .header("content-type", "application/json")
                .body(Full::new(Bytes::from_static(br#"{"all":true}"#)))
                .unwrap(),
            api(Method::POST, "/api/lnurl-invoices")
                .header("content-type", "application/json")
                .body(Full::new(Bytes::from_static(
                    br#"{"target":"alice@example.com","all":true}"#,
                )))
                .unwrap(),
        ]
    };
    let (receive_only, _) = state(dir.socket());
    for request in requests() {
        let (answer, body) = handled(&receive_only, request).await;
        assert_eq!(answer.status(), StatusCode::NOT_FOUND);
        assert_eq!(problem_type(&body), "/problems/web-not-found");
    }
    assert!(daemon.seen().is_empty());

    let (sending, _) = state_allowing(dir.socket(), true);
    for request in requests() {
        let (answer, body) = handled(&sending, request).await;
        assert_eq!(answer.status(), StatusCode::OK);
        assert!(verifies(&answer, &body, SignedBy::Session(&session())));
    }
    let seen: Vec<(Method, String)> = daemon
        .seen()
        .iter()
        .map(|seen| (seen.method.clone(), seen.target.clone()))
        .collect();
    assert_eq!(
        seen,
        [
            (Method::GET, "/onchain-fee-estimates".to_string()),
            (
                Method::POST,
                "/onchain-payments/preflight-tiers".to_string()
            ),
            (Method::POST, "/lnurl-invoices".to_string()),
        ]
    );
}

#[tokio::test]
async fn activity_forwards_its_cursor_and_signs_the_daemons_answer() {
    let dir = Dir::new("activity");
    let daemon = Daemon::start(&dir.socket(), |seen| match seen.target.as_str() {
        "/activity?cursor=bad" => json(
            StatusCode::BAD_REQUEST,
            r#"{"type":"/problems/invalid-cursor"}"#,
        ),
        _ => json(StatusCode::OK, r#"{"entries":[]}"#),
    });
    let (state, _) = state(dir.socket());
    for (target, status, expected) in [
        ("/api/activity", StatusCode::OK, r#"{"entries":[]}"#),
        (
            "/api/activity?cursor=activity.3132",
            StatusCode::OK,
            r#"{"entries":[]}"#,
        ),
        (
            "/api/activity?cursor=bad",
            StatusCode::BAD_REQUEST,
            r#"{"type":"/problems/invalid-cursor"}"#,
        ),
    ] {
        let (answer, body) = handled(&state, empty_body(api(Method::GET, target))).await;
        assert_eq!(answer.status(), status, "{target}");
        assert_eq!(&body[..], expected.as_bytes(), "{target}");
        assert!(
            verifies(&answer, &body, SignedBy::Session(&session())),
            "{target}"
        );
    }
    let targets: Vec<String> = daemon.seen().into_iter().map(|seen| seen.target).collect();
    assert_eq!(
        targets,
        [
            "/activity",
            "/activity?cursor=activity.3132",
            "/activity?cursor=bad",
        ]
    );
}

#[tokio::test]
async fn a_body_over_64_kib_counted_while_reading_is_refused_signed_and_never_sent() {
    let dir = Dir::new("long-body");
    let daemon = Daemon::start(&dir.socket(), |_| json(StatusCode::OK, "{}"));
    let (state, _) = state(dir.socket());
    let long = vec![b' '; 64 * 1024 + 1];
    let (answer, body) = handled(
        &state,
        api(Method::POST, "/api/invoices")
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(long)))
            .unwrap(),
    )
    .await;
    assert_eq!(answer.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(problem_type(&body), "/problems/web-too-large");
    assert!(verifies(&answer, &body, SignedBy::Session(&session())));
    assert!(daemon.seen().is_empty());
}

#[tokio::test]
async fn an_answer_over_1_mib_is_a_signed_502_of_its_own() {
    let dir = Dir::new("long-answer");
    let _daemon = Daemon::start(&dir.socket(), |_| Reply::Json {
        status: StatusCode::OK,
        location: None,
        body: vec![b' '; MAX_ANSWER + 1],
    });
    let (state, stderr) = state(dir.socket());
    let (answer, body) = handled(&state, empty_body(api(Method::GET, "/api/channels"))).await;
    assert_eq!(answer.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(problem_type(&body), "/problems/web-response-too-large");
    assert!(verifies(&answer, &body, SignedBy::Session(&session())));
    assert_eq!(
        stderr.text(),
        format!("error: the daemon's answer to GET /api/channels is over {MAX_ANSWER} bytes\n")
    );
}

#[tokio::test]
async fn a_daemon_that_closes_unanswered_is_a_signed_502_that_it_may_have_acted() {
    let dir = Dir::new("closes");
    let _daemon = Daemon::start(&dir.socket(), |_| Reply::Close);
    let (state, stderr) = state(dir.socket());
    let (answer, body) = handled(&state, empty_body(api(Method::POST, "/api/addresses"))).await;
    assert_eq!(answer.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(problem_type(&body), "/problems/web-daemon-failed");
    assert!(verifies(&answer, &body, SignedBy::Session(&session())));
    assert!(
        stderr
            .text()
            .starts_with("error: sending POST /api/addresses to the daemon: "),
        "{}",
        stderr.text()
    );
}

#[tokio::test]
async fn a_daemon_that_is_not_there_is_a_signed_502_naming_its_socket() {
    let dir = Dir::new("missing");
    let (state, stderr) = state(dir.socket());
    let (answer, body) = handled(&state, empty_body(api(Method::GET, "/api/node"))).await;
    assert_eq!(answer.status(), StatusCode::BAD_GATEWAY);
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["type"], "/problems/web-daemon-unreachable");
    assert_eq!(json["socket"], dir.socket().display().to_string());
    assert_eq!(json["status"], 502);
    assert!(verifies(&answer, &body, SignedBy::Session(&session())));
    assert!(
        stderr.text().starts_with(&format!(
            "error: connecting to the daemon at {} for GET /api/node: ",
            dir.socket().display()
        )),
        "{}",
        stderr.text()
    );
}

/// The id a page presents for the code of `bytes`, as spec 01 derives it.
fn id_hex(port: u16, bytes: [u8; 32]) -> String {
    use bitcoin_hashes::{Hash, HashEngine, sha256};
    let mut engine = sha256::Hash::engine();
    engine.input(format!("tender-web/id\0http://127.0.0.1:{port}\0").as_bytes());
    engine.input(&bytes);
    crate::hex::encode(&sha256::Hash::from_engine(engine).to_byte_array())
}

/// An exchange presenting the id of the code of `bytes`.
fn exchange_of(bytes: [u8; 32]) -> Request<Full<Bytes>> {
    request(Method::POST, "/session")
        .header("tender-nonce", NONCE_HEX)
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(format!(
            r#"{{"id":"{}"}}"#,
            id_hex(PORT, bytes)
        ))))
        .unwrap()
}

/// An exchange presenting link 1's id.
fn exchange_request() -> Request<Full<Bytes>> {
    exchange_of([1; 32])
}

#[tokio::test]
async fn an_exchange_answers_a_session_signed_under_the_code_and_a_reuse_used_and_closes_it() {
    let dir = Dir::new("exchange");
    let (state, stderr) = state(dir.socket());
    let printed = locked(&state.credentials)
        .print_link(&state.config, Instant::now(), Fresh([9; 32]))
        .unwrap();
    let presented = || exchange_of([9; 32]);
    let (opened, body) = handled(&state, presented()).await;
    assert_eq!(opened.status(), StatusCode::OK);
    assert_eq!(header(&opened, "content-type"), Some(JSON));
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let token = json["token"].as_str().unwrap().to_string();
    assert_eq!(token.len(), 64);
    assert!(verifies(
        &opened,
        &body,
        SignedBy::Code(&printed.code, &nonce())
    ));

    let (used, body) = handled(&state, presented()).await;
    assert_eq!(used.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(problem_type(&body), "/problems/web-link-used");
    assert_eq!(
        header(&used, "www-authenticate"),
        Some(r#"Bearer realm="tender-web""#)
    );
    assert!(verifies(
        &used,
        &body,
        SignedBy::Code(&printed.code, &nonce())
    ));
    assert!(
        locked(&state.credentials)
            .session(&Token::from_hex(token.as_bytes()).unwrap())
            .is_none()
    );
    let (again, _) = handled(&state, presented()).await;
    assert_eq!(again.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        stderr.text(),
        "code 2 opened session 2\ncode 2 used again; session 2 closed\n"
    );
}

#[tokio::test]
async fn an_exchange_for_no_live_link_is_unsigned_and_a_bad_body_is_a_bad_session() {
    let dir = Dir::new("exchange-refused");
    let (state, _) = state(dir.socket());
    let unknown = request(Method::POST, "/session")
        .header("tender-nonce", NONCE_HEX)
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(format!(r#"{{"id":"{HASH}"}}"#))))
        .unwrap();
    let (answer, body) = handled(&state, unknown).await;
    assert_eq!(answer.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(problem_type(&body), "/problems/web-link-unknown");
    assert_eq!(header(&answer, "tender-mac"), None);
    assert_eq!(
        header(&answer, "www-authenticate"),
        Some(r#"Bearer realm="tender-web""#)
    );
    let bad = request(Method::POST, "/session")
        .header("tender-nonce", NONCE_HEX)
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from_static(b"{}")))
        .unwrap();
    let (answer, body) = handled(&state, bad).await;
    assert_eq!(answer.status(), StatusCode::BAD_REQUEST);
    assert_eq!(problem_type(&body), "/problems/web-bad-session");
    assert_eq!(header(&answer, "tender-mac"), None);
}

#[tokio::test]
async fn a_ticket_is_signed_and_opens_one_stream_even_with_the_daemon_down() {
    let dir = Dir::new("ticket");
    let (state, _) = state(dir.socket());
    let (answer, body) = handled(&state, empty_body(api(Method::POST, "/api/events/ticket"))).await;
    assert_eq!(answer.status(), StatusCode::OK);
    assert!(verifies(&answer, &body, SignedBy::Session(&session())));
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let ticket = json["ticket"].as_str().unwrap().to_string();
    let stream = || {
        empty_body(request(
            Method::GET,
            &format!("/api/events?ticket={ticket}"),
        ))
    };
    let (down, body) = handled(&state, stream()).await;
    assert_eq!(down.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(problem_type(&body), "/problems/web-daemon-unreachable");
    assert_eq!(header(&down, "tender-mac"), None);
    let (spent, _) = handled(&state, stream()).await;
    assert_eq!(spent.status(), StatusCode::UNAUTHORIZED);
}

/// Takes a ticket of `byte`s for session 1 and asks for its stream, without waiting on the
/// answer.
fn open_stream_with(state: &Arc<State<Captured>>, byte: u8) -> tokio::task::JoinHandle<Answer> {
    let ticket = locked(&state.credentials)
        .ticket(
            SessionNumber::for_test(1),
            Instant::now(),
            Fresh([byte; 32]),
        )
        .unwrap();
    let ticket: serde_json::Value = serde_json::from_slice(ticket.as_bytes()).unwrap();
    let request = empty_body(request(
        Method::GET,
        &format!("/api/events?ticket={}", ticket["ticket"].as_str().unwrap()),
    ));
    tokio::spawn(handle(Arc::clone(state), request))
}

fn open_stream(state: &Arc<State<Captured>>) -> tokio::task::JoinHandle<Answer> {
    open_stream_with(state, 0x5e)
}

/// A fake daemon whose stream head waits for the sender returned; the receiver gives the feed
/// of its body once the head is sent.
fn stream_daemon(socket: &PathBuf) -> (Daemon, oneshot::Sender<()>, oneshot::Receiver<Feed>) {
    let (release, head) = oneshot::channel();
    let (give, fed_by) = oneshot::channel();
    let pending = Mutex::new(Some((head, give)));
    let daemon = Daemon::start(socket, move |_| {
        let (head, fed) = locked(&pending).take().unwrap();
        Reply::Events { head, fed }
    });
    (daemon, release, fed_by)
}

/// Asserts the bridge still holds the daemon's stream open.
async fn still_open(feed: &Feed) {
    assert!(
        tokio::time::timeout(Duration::from_millis(100), feed.closed())
            .await
            .is_err()
    );
}

/// Asserts `body` relays what the daemon sends next.
async fn relays(feed: &Feed, body: &mut UnsyncBoxBody<Bytes, hyper::Error>) {
    feed.send(Ok(Bytes::from_static(b": ping\n\n")))
        .await
        .unwrap();
    let frame = tokio::time::timeout(Duration::from_secs(5), body.frame())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(frame.into_data().unwrap(), ": ping\n\n");
}

#[tokio::test]
async fn the_streams_head_waits_for_the_daemons_and_then_relays_its_bytes() {
    let dir = Dir::new("stream-head");
    let (daemon, release, feed) = stream_daemon(&dir.socket());
    let (state, _) = state(dir.socket());
    let mut answer = open_stream(&state);
    assert!(
        tokio::time::timeout(Duration::from_millis(200), &mut answer)
            .await
            .is_err()
    );
    release.send(()).unwrap();
    let answer = answer.await.unwrap();
    assert_eq!(answer.status(), StatusCode::OK);
    assert_eq!(header(&answer, "content-type"), Some(EVENT_STREAM));
    assert_eq!(header(&answer, "tender-mac"), None);
    assert_secured(&answer);
    let seen = daemon.seen();
    assert_eq!(seen[0].target, "/events");
    assert_eq!(seen[0].headers["accept"], EVENT_STREAM);
    let feed = feed.await.unwrap();
    feed.send(Ok(Bytes::from_static(b"event: changed\n\n")))
        .await
        .unwrap();
    let mut body = answer.into_body();
    let frame = body.frame().await.unwrap().unwrap();
    assert_eq!(frame.into_data().unwrap(), "event: changed\n\n");
}

#[tokio::test]
async fn a_client_that_drops_its_stream_ends_the_daemons_subscription() {
    let dir = Dir::new("stream-drop");
    let (_daemon, release, feed) = stream_daemon(&dir.socket());
    let (state, _) = state(dir.socket());
    release.send(()).unwrap();
    let answer = open_stream(&state).await.unwrap();
    let feed = feed.await.unwrap();
    still_open(&feed).await;
    drop(answer);
    tokio::time::timeout(Duration::from_secs(5), feed.closed())
        .await
        .unwrap();
}

#[tokio::test]
async fn a_reuse_of_its_link_ends_its_sessions_stream() {
    let dir = Dir::new("stream-reuse");
    let (_daemon, release, feed) = stream_daemon(&dir.socket());
    let (state, _) = state(dir.socket());
    release.send(()).unwrap();
    let mut body = open_stream(&state).await.unwrap().into_body();
    let feed = feed.await.unwrap();
    relays(&feed, &mut body).await;
    let (used, _) = handled(&state, exchange_request()).await;
    assert_eq!(used.status(), StatusCode::UNAUTHORIZED);
    let end = tokio::time::timeout(Duration::from_secs(5), body.frame())
        .await
        .unwrap();
    assert!(end.is_none());
}

#[tokio::test]
async fn a_stream_whose_session_closed_before_it_was_registered_is_refused() {
    let dir = Dir::new("stream-closed");
    let (state, _) = state(dir.socket());
    handled(&state, exchange_request()).await;
    let answer = stream(
        &state,
        &Method::GET,
        "/api/events",
        SessionNumber::for_test(1),
    )
    .await;
    assert_eq!(answer.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(header(&answer, "tender-mac"), None);
}

#[tokio::test]
async fn no_line_on_stderr_holds_a_credential_of_the_request() {
    let dir = Dir::new("no-credential");
    let (state, stderr) = state(dir.socket());
    let ticket = locked(&state.credentials)
        .ticket(
            SessionNumber::for_test(1),
            Instant::now(),
            Fresh([0x5e; 32]),
        )
        .unwrap();
    let ticket: serde_json::Value = serde_json::from_slice(ticket.as_bytes()).unwrap();
    let ticket = ticket["ticket"].as_str().unwrap().to_string();
    handled(&state, empty_body(api(Method::GET, "/api/node"))).await;
    handled(
        &state,
        empty_body(request(
            Method::GET,
            &format!("/api/events?ticket={ticket}"),
        )),
    )
    .await;
    handled(&state, exchange_request()).await;
    let text = stderr.text();
    assert!(text.contains("GET /api/node"), "{text}");
    assert!(text.contains("GET /api/events:"), "{text}");
    for secret in [
        token().expose_hex_for_test(),
        key().expose_hex_for_test(),
        code().expose_hex_for_test(),
        ticket,
        id_hex(PORT, [1; 32]),
        NONCE_HEX.to_string(),
    ] {
        assert!(!text.contains(&secret), "{text}");
    }
    assert_eq!(
        format!("{:?}", Ticket::new([0x5e; 32])),
        "Ticket(<redacted>)"
    );
}

/// Lines a test types into the bridge's terminal; dropping the sender ends its input.
struct Keys(std_mpsc::Receiver<&'static [u8]>, &'static [u8]);

impl Read for Keys {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.1.is_empty() {
            match self.0.recv() {
                Ok(bytes) => self.1 = bytes,
                Err(_) => return Ok(0),
            }
        }
        let count = self.1.len().min(buffer.len());
        buffer[..count].copy_from_slice(&self.1[..count]);
        self.1 = &self.1[count..];
        Ok(count)
    }
}

/// A stdout that takes one write, then refuses every write.
struct OneLine(Captured);

impl Write for OneLine {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.0.text().contains('\n') {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        self.0.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A stdin whose every read fails.
struct Unreadable;

impl Read for Unreadable {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        Err(io::Error::other("the terminal is gone"))
    }
}

/// Waits until `captured` holds `lines` lines.
async fn lines(captured: &Captured, lines: usize) -> Vec<String> {
    for _ in 0..500 {
        let text = captured.text();
        if text.lines().count() >= lines {
            return text.lines().map(str::to_string).collect();
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("no {lines} lines in {:?}", captured.text());
}

fn port_of(link: &str) -> u16 {
    let rest = link.strip_prefix("http://127.0.0.1:").unwrap();
    rest.split('/').next().unwrap().parse().unwrap()
}

/// The raw answer to `request`, sent over a connection of its own.
async fn raw(port: u16, request: String) -> String {
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .await
        .unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer).await.unwrap();
    String::from_utf8(answer).unwrap()
}

fn get(port: u16, target: &str) -> String {
    format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n")
}

#[tokio::test]
async fn over_a_real_socket_it_prints_a_link_per_enter_and_serves_until_stopped() {
    let dir = Dir::new("serve");
    let (keys, typed) = std_mpsc::channel();
    let (stdout, stderr) = (Captured::default(), Captured::default());
    let (stop, stopped) = oneshot::channel::<()>();
    let options = Options {
        allow_send: false,
        port: "0".parse().unwrap(),
        socket: dir.socket(),
        assets: ASSETS,
    };
    let terminal = Terminal {
        stdin: io::BufReader::new(Keys(typed, b"")),
        stdout: stdout.clone(),
        stderr: stderr.clone(),
    };
    let served = tokio::spawn(serve(options, terminal, async {
        let _ = stopped.await;
    }));
    let first = lines(&stdout, 2).await;
    let port = port_of(&first[0]);
    assert_eq!(first[0], format!("http://127.0.0.1:{port}/"));
    let code = first[1].strip_prefix("Code: ").unwrap();
    assert!(crate::hex::decode::<32>(code.as_bytes()).is_some());

    keys.send(b"\xff\xfe\n").unwrap();
    let both = lines(&stdout, 4).await;
    assert_eq!(both.len(), 4);
    assert_eq!(both[2], first[0]);
    assert_ne!(both[1], both[3]);
    assert_eq!(
        stderr.text(),
        "code 1, single use, valid 60 s:\ncode 2, single use, valid 60 s:\n"
    );

    let fragment = raw(port, get(port, "/app.js#x")).await;
    assert!(fragment.starts_with("HTTP/1.1 200 OK\r\n"), "{fragment}");
    assert!(fragment.ends_with("export {};"), "{fragment}");
    let http2 = raw(port, "PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_string()).await;
    assert_eq!(http2, "");
    let unparsed = raw(
        port,
        format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nno colon\r\n\r\n"),
    )
    .await;
    assert!(
        unparsed.starts_with("HTTP/1.1 400 Bad Request\r\n"),
        "{unparsed}"
    );
    assert!(!unparsed.contains("content-security-policy"), "{unparsed}");

    drop(keys);
    tokio::time::sleep(Duration::from_millis(50)).await;
    let after_eof = raw(port, get(port, "/")).await;
    assert!(after_eof.starts_with("HTTP/1.1 200 OK\r\n"), "{after_eof}");
    assert_eq!(stdout.text().lines().count(), 4);

    let _idle = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .await
        .unwrap();
    stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), served)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn a_stdout_that_fails_is_said_and_stops_only_the_reading_of_enter() {
    let dir = Dir::new("broken-stdout");
    let (keys, typed) = std_mpsc::channel();
    let (stdout, stderr) = (Captured::default(), Captured::default());
    let (stop, served) = started(
        &dir,
        io::BufReader::new(Keys(typed, b"")),
        OneLine(stdout.clone()),
        stderr.clone(),
    );
    let port = port_of(&lines(&stdout, 1).await.remove(0));
    keys.send(b"\n").unwrap();
    lines(&stderr, 3).await;
    let _ = keys.send(b"\n");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        stderr.text(),
        "code 1, single use, valid 60 s:\ncode 2, single use, valid 60 s:\nerror: writing a \
         code to stdout; Enter prints no more codes: broken pipe\n"
    );
    let page = raw(port, get(port, "/")).await;
    assert!(page.starts_with("HTTP/1.1 200 OK\r\n"), "{page}");
    stop.send(()).unwrap();
    served.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_stdin_that_fails_is_said_and_stops_only_the_reading_of_enter() {
    let dir = Dir::new("broken-stdin");
    let (stdout, stderr) = (Captured::default(), Captured::default());
    let (stop, served) = started(
        &dir,
        io::BufReader::new(Unreadable),
        stdout.clone(),
        stderr.clone(),
    );
    let port = port_of(&lines(&stdout, 1).await.remove(0));
    lines(&stderr, 2).await;
    assert_eq!(
        stderr.text(),
        "code 1, single use, valid 60 s:\nerror: reading Enter from stdin; Enter prints no more \
         codes: the terminal is gone\n"
    );
    let page = raw(port, get(port, "/")).await;
    assert!(page.starts_with("HTTP/1.1 200 OK\r\n"), "{page}");
    stop.send(()).unwrap();
    served.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_taken_port_refuses_the_start_naming_it() {
    let dir = Dir::new("taken");
    let taken = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = taken.local_addr().unwrap().port();
    let terminal = Terminal {
        stdin: io::BufReader::new(io::empty()),
        stdout: Captured::default(),
        stderr: Captured::default(),
    };
    let options = Options {
        allow_send: false,
        port: port.to_string().parse().unwrap(),
        socket: dir.socket(),
        assets: ASSETS,
    };
    let error = serve(options, terminal, std::future::pending())
        .await
        .unwrap_err();
    assert!(matches!(error, StartError::Bind { port: named, .. } if named == port));
    assert_eq!(error.to_string(), format!("listening on 127.0.0.1:{port}"));
}

/// Sends `request` to the bridge on `port` over a connection of its own.
async fn send(port: u16, request: Request<Full<Bytes>>) -> Response<Incoming> {
    let stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .await
        .unwrap();
    let (mut sender, connection) = client::handshake(TokioIo::new(stream)).await.unwrap();
    tokio::spawn(connection);
    sender.send_request(request).await.unwrap()
}

async fn json_of(response: Response<Incoming>) -> serde_json::Value {
    serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap()
}

#[tokio::test]
async fn stopping_with_a_stream_open_over_a_real_socket_returns_and_ends_it() {
    let dir = Dir::new("serve-stream");
    let (_daemon, release, feed) = stream_daemon(&dir.socket());
    release.send(()).unwrap();
    let stdout = Captured::default();
    let (stop, stopped) = oneshot::channel::<()>();
    let options = Options {
        allow_send: false,
        port: "0".parse().unwrap(),
        socket: dir.socket(),
        assets: ASSETS,
    };
    let terminal = Terminal {
        stdin: io::BufReader::new(io::empty()),
        stdout: stdout.clone(),
        stderr: Captured::default(),
    };
    let served = tokio::spawn(serve(options, terminal, async {
        let _ = stopped.await;
    }));
    let printed = lines(&stdout, 2).await;
    let port = port_of(&printed[0]);
    let code: [u8; 32] =
        crate::hex::decode(printed[1].strip_prefix("Code: ").unwrap().as_bytes()).unwrap();
    let host = format!("127.0.0.1:{port}");
    let session = json_of(
        send(
            port,
            request_to(&host, Method::POST, "/session")
                .header("tender-nonce", NONCE_HEX)
                .header("content-type", "application/json")
                .body(Full::new(Bytes::from(format!(
                    r#"{{"id":"{}"}}"#,
                    id_hex(port, code)
                ))))
                .unwrap(),
        )
        .await,
    )
    .await;
    let ticket = json_of(
        send(
            port,
            request_to(&host, Method::POST, "/api/events/ticket")
                .header(
                    "authorization",
                    format!("Bearer {}", session["token"].as_str().unwrap()),
                )
                .header("tender-nonce", NONCE_HEX)
                .body(Full::new(Bytes::new()))
                .unwrap(),
        )
        .await,
    )
    .await;
    let events = send(
        port,
        empty_body(request_to(
            &host,
            Method::GET,
            &format!("/api/events?ticket={}", ticket["ticket"].as_str().unwrap()),
        )),
    )
    .await;
    assert_eq!(events.status(), StatusCode::OK);
    let feed = feed.await.unwrap();
    let mut body = events.into_body();
    feed.send(Ok(Bytes::from_static(b": ping\n\n")))
        .await
        .unwrap();
    let frame = body.frame().await.unwrap().unwrap();
    assert_eq!(frame.into_data().unwrap(), ": ping\n\n");

    stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), served)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let end = tokio::time::timeout(Duration::from_secs(5), body.frame())
        .await
        .unwrap();
    assert!(matches!(end, Some(Err(_))), "{end:?}");
    drop(feed);
}

#[tokio::test]
async fn a_connection_that_sends_no_request_head_in_time_is_closed() {
    let dir = Dir::new("idle");
    let stdout = Captured::default();
    let options = Options {
        allow_send: false,
        port: "0".parse().unwrap(),
        socket: dir.socket(),
        assets: ASSETS,
    };
    let terminal = Terminal {
        stdin: io::BufReader::new(io::empty()),
        stdout: stdout.clone(),
        stderr: Captured::default(),
    };
    tokio::spawn(serve(options, terminal, std::future::pending()));
    let port = port_of(&lines(&stdout, 1).await.remove(0));
    let opened = Instant::now();
    let mut idle = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .await
        .unwrap();
    let mut answer = Vec::new();
    tokio::time::timeout(READ_TIMEOUT * 10, idle.read_to_end(&mut answer))
        .await
        .unwrap()
        .unwrap();
    assert!(opened.elapsed() >= READ_TIMEOUT);
    assert_eq!(answer, b"");
}

type Served = tokio::task::JoinHandle<Result<(), StartError>>;

/// `serve` on a port the system picks, stopped by the sender returned.
fn started<I, O>(dir: &Dir, stdin: I, stdout: O, stderr: Captured) -> (oneshot::Sender<()>, Served)
where
    I: BufRead + Send + 'static,
    O: Write + Send + 'static,
{
    let (stop, stopped) = oneshot::channel::<()>();
    let options = Options {
        allow_send: false,
        port: "0".parse().unwrap(),
        socket: dir.socket(),
        assets: ASSETS,
    };
    let terminal = Terminal {
        stdin,
        stdout,
        stderr,
    };
    let served = tokio::spawn(serve(options, terminal, async {
        let _ = stopped.await;
    }));
    (stop, served)
}

#[tokio::test]
async fn it_listens_on_127_0_0_1_alone() {
    let dir = Dir::new("loopback");
    let stdout = Captured::default();
    let (stop, served) = started(&dir, io::empty(), stdout.clone(), Captured::default());
    let port = port_of(&lines(&stdout, 1).await.remove(0));
    assert!(
        TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .is_ok()
    );
    let elsewhere = TcpStream::connect((Ipv4Addr::new(127, 0, 0, 2), port))
        .await
        .unwrap_err();
    assert_eq!(elsewhere.kind(), io::ErrorKind::ConnectionRefused);
    stop.send(()).unwrap();
    served.await.unwrap().unwrap();
}

/// Fails to compile when `Refusal` gains a variant, so the list below is extended with it.
fn listed(refusal: Refusal) {
    match refusal {
        Refusal::BadNonce
        | Refusal::BadPath
        | Refusal::BadRequestLine
        | Refusal::BadSession
        | Refusal::CrossSite
        | Refusal::LinkUnknown
        | Refusal::LinkUsed
        | Refusal::MethodNotAllowed { .. }
        | Refusal::NoOrigin
        | Refusal::NotFound
        | Refusal::NotJson
        | Refusal::Preflight { .. }
        | Refusal::TooLarge
        | Refusal::Unauthorized
        | Refusal::UnexpectedBody
        | Refusal::WrongHost
        | Refusal::WrongOrigin => {}
    }
}

#[tokio::test]
async fn every_refusal_answers_its_status_type_title_detail_and_headers() {
    for refusal in [
        Refusal::BadNonce,
        Refusal::BadPath,
        Refusal::BadRequestLine,
        Refusal::BadSession,
        Refusal::CrossSite,
        Refusal::LinkUnknown,
        Refusal::LinkUsed,
        Refusal::MethodNotAllowed { allow: "GET" },
        Refusal::NoOrigin,
        Refusal::NotFound,
        Refusal::NotJson,
        Refusal::Preflight { allow: "POST" },
        Refusal::TooLarge,
        Refusal::Unauthorized,
        Refusal::UnexpectedBody,
        Refusal::WrongHost,
        Refusal::WrongOrigin,
    ] {
        listed(refusal);
        let (head, body) = refused(refusal, None).into_parts();
        let body = body.collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "type": refusal.problem_type(),
                "title": refusal.title(),
                "status": refusal.status().as_u16(),
                "detail": refusal.detail(),
                "causes": [],
            })
        );
        assert_eq!(head.status, refusal.status());
        assert_eq!(head.headers["content-type"], PROBLEM);
        assert_eq!(
            head.headers
                .get("allow")
                .map(|allow| allow.to_str().unwrap()),
            refusal.allow()
        );
        assert_eq!(
            head.headers
                .get("www-authenticate")
                .map(|challenge| challenge.to_str().unwrap()),
            refusal.challenge()
        );
    }
}

fn exchange_with<B>(body: B) -> Request<B> {
    request(Method::POST, "/session")
        .header("tender-nonce", NONCE_HEX)
        .header("content-type", "application/json")
        .body(body)
        .unwrap()
}

fn new_invoice_with<B>(body: B) -> Request<B> {
    api(Method::POST, "/api/invoices")
        .header("content-type", "application/json")
        .body(body)
        .unwrap()
}

#[tokio::test]
async fn a_page_body_that_breaks_is_a_400_signed_on_the_api_and_said_once_for_an_exchange() {
    let dir = Dir::new("snapped");
    let daemon = Daemon::start(&dir.socket(), |_| json(StatusCode::OK, "{}"));
    let (state, stderr) = state(dir.socket());
    let (answer, body) = handled(&state, new_invoice_with(Snapped)).await;
    assert_eq!(answer.status(), StatusCode::BAD_REQUEST);
    assert_eq!(problem_type(&body), "/problems/web-body-unreadable");
    assert!(verifies(&answer, &body, SignedBy::Session(&session())));
    for _ in 0..2 {
        let (answer, body) = handled(&state, exchange_with(Snapped)).await;
        assert_eq!(answer.status(), StatusCode::BAD_REQUEST);
        assert_eq!(problem_type(&body), "/problems/web-body-unreadable");
        assert_eq!(header(&answer, "tender-mac"), None);
    }
    assert_eq!(
        stderr.text(),
        "error: reading the body of POST /api/invoices: connection reset\nerror: reading the \
         body of POST /session: connection reset; later failures of an exchange's body are not \
         said\n"
    );
    assert!(daemon.seen().is_empty());
}

#[tokio::test]
async fn a_page_body_not_whole_in_time_is_a_408_signed_on_the_api_and_unsigned_on_an_exchange() {
    let dir = Dir::new("stalled");
    let daemon = Daemon::start(&dir.socket(), |_| json(StatusCode::OK, "{}"));
    let (state, stderr) = state(dir.socket());
    let started = Instant::now();
    let (answer, body) = tokio::time::timeout(
        READ_TIMEOUT * 10,
        handled(&state, new_invoice_with(Stalled)),
    )
    .await
    .unwrap();
    assert!(started.elapsed() >= READ_TIMEOUT);
    assert_eq!(answer.status(), StatusCode::REQUEST_TIMEOUT);
    assert_eq!(problem_type(&body), "/problems/web-body-timeout");
    assert!(verifies(&answer, &body, SignedBy::Session(&session())));
    let (answer, body) = handled(&state, exchange_with(Stalled)).await;
    assert_eq!(answer.status(), StatusCode::REQUEST_TIMEOUT);
    assert_eq!(problem_type(&body), "/problems/web-body-timeout");
    assert_eq!(header(&answer, "tender-mac"), None);
    assert_eq!(
        stderr.text(),
        "error: the body of POST /api/invoices was not whole within 0 s\nerror: the body of \
         POST /session was not whole within 0 s; later failures of an exchange's body are not \
         said\n"
    );
    assert!(daemon.seen().is_empty());
}

#[tokio::test]
async fn an_exchange_body_over_64_kib_is_refused_unsigned() {
    let dir = Dir::new("long-exchange");
    let (state, _) = state(dir.socket());
    let long = Full::new(Bytes::from(vec![b' '; 64 * 1024 + 1]));
    let (answer, body) = handled(&state, exchange_with(long)).await;
    assert_eq!(answer.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(problem_type(&body), "/problems/web-too-large");
    assert_eq!(header(&answer, "tender-mac"), None);
}

/// A daemon on `socket` that answers each request's head with `answer`, whatever it was, and
/// closes the connection.
fn raw_daemon(socket: &PathBuf, answer: &'static [u8]) {
    let listener = UnixListener::bind(socket).unwrap();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut byte = [0; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    if stream.read(&mut byte).await.unwrap() == 0 {
                        return;
                    }
                    head.extend_from_slice(&byte);
                }
                stream.write_all(answer).await.unwrap();
            });
        }
    });
}

#[tokio::test]
async fn a_daemon_that_answers_101_is_a_502_signed_on_the_api_and_unsigned_on_a_stream() {
    let dir = Dir::new("switching");
    raw_daemon(&dir.socket(), b"HTTP/1.1 101 Switching Protocols\r\n\r\n");
    let (state, stderr) = state(dir.socket());
    let (answer, body) = handled(&state, empty_body(api(Method::GET, "/api/node"))).await;
    assert_eq!(answer.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(problem_type(&body), "/problems/web-daemon-failed");
    assert!(verifies(&answer, &body, SignedBy::Session(&session())));
    let (head, body) = open_stream(&state).await.unwrap().into_parts();
    let body = body.collect().await.unwrap().to_bytes();
    assert_eq!(head.status, StatusCode::BAD_GATEWAY);
    assert_eq!(problem_type(&body), "/problems/web-daemon-failed");
    assert!(!head.headers.contains_key("tender-mac"));
    assert_eq!(
        stderr.text(),
        "error: the daemon answered GET /api/node with 101 Switching Protocols, which ends no \
         request\nerror: the daemon answered GET /api/events with 101 Switching Protocols, which \
         ends no request\n"
    );
}

#[tokio::test]
async fn a_daemon_answer_that_breaks_after_its_head_is_a_signed_502() {
    let dir = Dir::new("breaks");
    raw_daemon(
        &dir.socket(),
        b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 10\r\n\r\n{",
    );
    let (state, stderr) = state(dir.socket());
    let (answer, body) = handled(&state, empty_body(api(Method::GET, "/api/node"))).await;
    assert_eq!(answer.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(problem_type(&body), "/problems/web-daemon-failed");
    assert!(verifies(&answer, &body, SignedBy::Session(&session())));
    assert!(
        stderr
            .text()
            .starts_with("error: reading the daemon's answer to GET /api/node: "),
        "{}",
        stderr.text()
    );
}

#[tokio::test]
async fn a_daemon_stream_that_breaks_ends_the_relayed_one_cleanly_and_is_said() {
    let dir = Dir::new("stream-breaks");
    let (_daemon, release, feed) = stream_daemon(&dir.socket());
    let (state, stderr) = state(dir.socket());
    release.send(()).unwrap();
    let mut body = open_stream(&state).await.unwrap().into_body();
    let feed = feed.await.unwrap();
    relays(&feed, &mut body).await;
    feed.send(Err(io::Error::other("gone"))).await.unwrap();
    let end = tokio::time::timeout(Duration::from_secs(5), body.frame())
        .await
        .unwrap();
    assert!(end.is_none(), "{end:?}");
    assert!(
        stderr
            .text()
            .starts_with("error: reading the daemon's answer to GET /api/events: "),
        "{}",
        stderr.text()
    );
}

#[tokio::test]
async fn past_the_connection_limit_a_connection_is_answered_503_and_it_is_said_once() {
    let dir = Dir::new("connections");
    let (stdout, stderr) = (Captured::default(), Captured::default());
    let (stop, served) = started(&dir, io::empty(), stdout.clone(), stderr.clone());
    let port = port_of(&lines(&stdout, 1).await.remove(0));
    let mut held = Vec::new();
    for _ in 0..MAX_CONNECTIONS {
        held.push(
            TcpStream::connect((Ipv4Addr::LOCALHOST, port))
                .await
                .unwrap(),
        );
    }
    for _ in 0..2 {
        let mut past = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        let mut answer = String::new();
        past.read_to_string(&mut answer).await.unwrap();
        assert!(
            answer.starts_with("HTTP/1.1 503 Service Unavailable\r\n"),
            "{answer}"
        );
        assert!(answer.contains("\r\ncontent-security-policy: "), "{answer}");
        let (_, body) = answer.split_once("\r\n\r\n").unwrap();
        assert_eq!(
            problem_type(&Bytes::from(body.to_string())),
            "/problems/web-too-many-connections"
        );
    }
    assert_eq!(
        stderr.text(),
        "code 1, single use, valid 60 s:\nerror: 64 connections are open; later ones are \
         refused, and not said\n"
    );
    drop(held);
    let mut page = String::new();
    for _ in 0..100 {
        page = raw(port, get(port, "/")).await;
        if page.starts_with("HTTP/1.1 200 OK\r\n") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(page.starts_with("HTTP/1.1 200 OK\r\n"), "{page}");
    stop.send(()).unwrap();
    served.await.unwrap().unwrap();
}

#[tokio::test]
async fn past_the_stream_limit_a_stream_is_answered_503_unsigned_and_it_is_said_once() {
    let dir = Dir::new("streams");
    let _daemon = Daemon::start(&dir.socket(), |_| Reply::Forever);
    let (state, stderr) = state(dir.socket());
    let mut relayed = Vec::new();
    for byte in 0..u8::try_from(MAX_STREAMS).unwrap() {
        let answer = open_stream_with(&state, byte).await.unwrap();
        assert_eq!(answer.status(), StatusCode::OK);
        relayed.push(answer);
    }
    for byte in [0xf0, 0xf1] {
        let (head, body) = open_stream_with(&state, byte).await.unwrap().into_parts();
        assert_eq!(head.status, StatusCode::SERVICE_UNAVAILABLE);
        let body = body.collect().await.unwrap().to_bytes();
        assert_eq!(problem_type(&body), "/problems/web-too-many-streams");
        assert!(!head.headers.contains_key("tender-mac"));
    }
    assert_eq!(
        stderr.text(),
        "error: 16 event streams are open; later ones are refused, and not said\n"
    );
    relayed.pop();
    let again = open_stream_with(&state, 0xf2).await.unwrap();
    assert_eq!(again.status(), StatusCode::OK);
}

const SENDS: [&str; 3] = [
    "/api/payments",
    "/api/payments/estimate-fee",
    "/api/payments/preflight",
];

fn send_to(target: &str) -> Request<Full<Bytes>> {
    api(Method::POST, target)
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from_static(br#"{"bolt11":"lnbcrt1"}"#)))
        .unwrap()
}

#[tokio::test]
async fn without_allow_send_a_send_is_a_404_that_never_reaches_the_daemon() {
    let dir = Dir::new("receive-only");
    let daemon = Daemon::start(&dir.socket(), |_| json(StatusCode::OK, "{}"));
    let (state, _) = state(dir.socket());
    for target in SENDS {
        let (answer, body) = handled(&state, send_to(target)).await;
        assert_eq!(answer.status(), StatusCode::NOT_FOUND, "{target}");
        assert_eq!(problem_type(&body), "/problems/web-not-found");
        assert_eq!(header(&answer, "allow"), None);
    }
    assert!(daemon.seen().is_empty());
}

#[tokio::test]
async fn with_allow_send_a_send_is_forwarded_and_its_409_signed_and_moved_under_api() {
    let dir = Dir::new("send");
    let daemon = Daemon::start(&dir.socket(), |_| Reply::Json {
        status: StatusCode::CONFLICT,
        location: Some(format!("/payments/{HASH}")),
        body: br#"{"type":"/problems/payment-exists"}"#.to_vec(),
    });
    let (state, _) = state_allowing(dir.socket(), true);
    for target in SENDS {
        let (answer, body) = handled(&state, send_to(target)).await;
        assert_eq!(answer.status(), StatusCode::CONFLICT, "{target}");
        assert_eq!(
            header(&answer, "location"),
            Some(format!("/api/payments/{HASH}").as_str())
        );
        assert!(verifies(&answer, &body, SignedBy::Session(&session())));
    }
    let seen: Vec<(Method, String)> = daemon
        .seen()
        .iter()
        .map(|seen| (seen.method.clone(), seen.target.clone()))
        .collect();
    assert_eq!(
        seen,
        ["/payments", "/payments/estimate-fee", "/payments/preflight"]
            .map(|target| (Method::POST, target.to_string()))
    );
}

#[tokio::test]
async fn without_allow_send_an_onchain_send_is_read_but_neither_made_nor_bumped() {
    let dir = Dir::new("onchain-read");
    let daemon = Daemon::start(&dir.socket(), |_| json(StatusCode::OK, "{}"));
    let (state, _) = state(dir.socket());
    for target in [
        "/api/onchain-payments".to_string(),
        format!("/api/onchain-payments/{HASH}/bump"),
    ] {
        let (answer, body) = handled(&state, send_to(&target)).await;
        assert_eq!(answer.status(), StatusCode::NOT_FOUND, "{target}");
        assert_eq!(header(&answer, "allow"), None, "{target}");
        assert_eq!(problem_type(&body), "/problems/web-not-found");
    }
    assert!(daemon.seen().is_empty());
    let read = format!("/api/onchain-payments/{HASH}");
    let (answer, body) = handled(&state, empty_body(api(Method::GET, &read))).await;
    assert_eq!(answer.status(), StatusCode::OK);
    assert!(verifies(&answer, &body, SignedBy::Session(&session())));
    let seen: Vec<(Method, String)> = daemon
        .seen()
        .iter()
        .map(|seen| (seen.method.clone(), seen.target.clone()))
        .collect();
    assert_eq!(seen, [(Method::GET, format!("/onchain-payments/{HASH}"))]);
}

#[tokio::test]
async fn with_allow_send_an_onchain_send_and_its_bump_forward_their_json_and_move_location() {
    let request: &[u8] = br#"{"fee_rate_sat_per_kvb":5000}"#;
    for status in [StatusCode::CREATED, StatusCode::OK, StatusCode::CONFLICT] {
        let dir = Dir::new(&format!("onchain-{}", status.as_u16()));
        let daemon = Daemon::start(&dir.socket(), move |_| Reply::Json {
            status,
            location: Some(format!("/onchain-payments/{HASH}")),
            body: b"{}".to_vec(),
        });
        let (state, _) = state_allowing(dir.socket(), true);
        for target in [
            "/api/onchain-payments".to_string(),
            format!("/api/onchain-payments/{HASH}/bump"),
        ] {
            let sent = api(Method::POST, &target)
                .header("content-type", "application/json")
                .body(Full::new(Bytes::from_static(request)))
                .unwrap();
            let (answer, body) = handled(&state, sent).await;
            assert_eq!(answer.status(), status, "{target}");
            assert_eq!(
                header(&answer, "location"),
                Some(format!("/api/onchain-payments/{HASH}").as_str()),
                "{target}"
            );
            assert!(verifies(&answer, &body, SignedBy::Session(&session())));
        }
        let seen = daemon.seen();
        assert_eq!(
            seen.iter()
                .map(|seen| (seen.method.clone(), seen.target.clone()))
                .collect::<Vec<_>>(),
            [
                (Method::POST, "/onchain-payments".to_string()),
                (Method::POST, format!("/onchain-payments/{HASH}/bump")),
            ]
        );
        assert!(seen.iter().all(|seen| seen.body == request
            && seen.headers.get(CONTENT_TYPE) == Some(&HeaderValue::from_static(JSON))
            && seen.headers.get(ACCEPT) == Some(&HeaderValue::from_static(JSON))));
    }
}

#[tokio::test]
async fn a_channel_close_reaches_the_daemon_only_with_allow_send() {
    let request: &[u8] = br#"{"mode":"cooperative"}"#;
    let target = format!("/api/channels/{HASH}/close");
    for allow_send in [false, true] {
        let dir = Dir::new(if allow_send { "close" } else { "no-close" });
        let daemon = Daemon::start(&dir.socket(), |_| json(StatusCode::OK, "{}"));
        let (state, _) = state_allowing(dir.socket(), allow_send);
        let sent = api(Method::POST, &target)
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from_static(request)))
            .unwrap();
        let (answer, body) = handled(&state, sent).await;
        let seen = daemon.seen();
        if allow_send {
            assert_eq!(answer.status(), StatusCode::OK);
            assert!(verifies(&answer, &body, SignedBy::Session(&session())));
            assert_eq!(
                seen.iter()
                    .map(|seen| (seen.method.clone(), seen.target.clone()))
                    .collect::<Vec<_>>(),
                [(Method::POST, format!("/channels/{HASH}/close"))]
            );
            assert!(seen.iter().all(|seen| seen.body == request));
        } else {
            assert_eq!(answer.status(), StatusCode::NOT_FOUND);
            assert!(answer.headers().get(MAC).is_none());
            assert_eq!(problem_type(&body), "/problems/web-not-found");
            assert!(seen.is_empty());
        }
    }
}

#[tokio::test]
async fn an_exchange_says_in_its_signed_answer_whether_the_session_may_send() {
    for allow_send in [false, true] {
        let dir = Dir::new(if allow_send { "can-send" } else { "cannot" });
        let (state, _) = state_allowing(dir.socket(), allow_send);
        locked(&state.credentials)
            .print_link(&state.config, Instant::now(), Fresh([2; 32]))
            .unwrap();
        let (answer, body) = handled(&state, exchange_of([2; 32])).await;
        assert_eq!(answer.status(), StatusCode::OK);
        assert!(verifies(
            &answer,
            &body,
            SignedBy::Code(&Code::new([2; 32]), &nonce())
        ));
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["can_send"], allow_send);
    }
}

#[tokio::test]
async fn with_allow_send_the_start_says_the_bridge_can_send() {
    let dir = Dir::new("warns");
    let (stdout, stderr) = (Captured::default(), Captured::default());
    let (stop, stopped) = oneshot::channel::<()>();
    let options = Options {
        allow_send: true,
        port: "0".parse().unwrap(),
        socket: dir.socket(),
        assets: ASSETS,
    };
    let terminal = Terminal {
        stdin: io::empty(),
        stdout: stdout.clone(),
        stderr: stderr.clone(),
    };
    let served = tokio::spawn(serve(options, terminal, async {
        let _ = stopped.await;
    }));
    lines(&stdout, 2).await;
    assert_eq!(
        stderr.text().lines().next(),
        Some(
            "--allow-send: a code printed here opens a session that can send from the wallet or \
             close its channel"
        )
    );
    stop.send(()).unwrap();
    served.await.unwrap().unwrap();
}
