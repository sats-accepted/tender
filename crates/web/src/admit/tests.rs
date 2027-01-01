//! Spec 01, The web bridge: each admission check, in order, by a test named after its rule.

use std::time::{Duration, Instant};

use http::{Method, Request, Version};
use proptest::prelude::*;

use super::*;
use crate::credential::{Code, Exchanged, Fresh};
use crate::mac::link_id;

const PORT: u16 = 4321;
const HOST_VALUE: &str = "127.0.0.1:4321";
const ORIGIN_VALUE: &str = "http://127.0.0.1:4321";
const ASSETS: &[Asset] = &[
    Asset {
        path: "/",
        content_type: "text/html",
        body: b"",
    },
    Asset {
        path: "/app.js",
        content_type: "text/javascript",
        body: b"",
    },
];
const NONCE_HEX: &str = "a0a1a2a3a4a5a6a7a8a9aaabacadaeaf";
const ISSUED: [u8; 32] = [0x77; 32];
const HASH: &str = "abababababababababababababababababababababababababababababababab";

fn config() -> Config {
    config_allowing(false)
}

fn config_allowing(allow_send: bool) -> Config {
    Config::new(PORT, allow_send, ASSETS).unwrap()
}

fn hash() -> String {
    HASH.to_string()
}

/// A run whose session 1 its link's reuse closed, and whose open session 2 holds a ticket.
struct Run {
    credentials: Credentials,
    now: Instant,
    closed: Token,
    token: Token,
    key: ResponseKey,
    ticket: Ticket,
}

fn run() -> Run {
    let now = Instant::now();
    let mut credentials = Credentials::new();
    let first = link_id(
        &config(),
        &credentials
            .print_link(&config(), now, Fresh([1; 32]))
            .unwrap()
            .code,
    );
    let second = link_id(
        &config(),
        &credentials
            .print_link(&config(), now, Fresh([2; 32]))
            .unwrap()
            .code,
    );
    credentials.exchange(&config(), &first, now, Fresh([3; 32]), Fresh([4; 32]));
    credentials.exchange(&config(), &first, now, Fresh([5; 32]), Fresh([6; 32]));
    let Exchanged::Opened { .. } =
        credentials.exchange(&config(), &second, now, Fresh([0xab; 32]), Fresh([8; 32]))
    else {
        panic!("not opened");
    };
    credentials
        .ticket(SessionNumber::for_test(2), now, Fresh([0x9a; 32]))
        .unwrap();
    Run {
        credentials,
        now,
        closed: Token::new([3; 32]),
        token: Token::new([0xab; 32]),
        key: ResponseKey::new([8; 32]),
        ticket: Ticket::new([0x9a; 32]),
    }
}

#[derive(Clone, Debug)]
struct Req {
    method: Method,
    target: String,
    version: Version,
    headers: Vec<(&'static str, String)>,
}

impl Req {
    fn new(method: Method, target: &str) -> Self {
        Self {
            method,
            target: target.to_string(),
            version: Version::HTTP_11,
            headers: vec![("host", HOST_VALUE.to_string())],
        }
    }

    fn with(mut self, name: &'static str, value: &str) -> Self {
        self.headers.push((name, value.to_string()));
        self
    }

    fn without(mut self, name: &str) -> Self {
        self.headers.retain(|(header, _)| *header != name);
        self
    }

    fn set(self, name: &'static str, value: &str) -> Self {
        self.without(name).with(name, value)
    }

    fn parts(&self) -> Parts {
        let builder = Request::builder()
            .method(self.method.clone())
            .uri(&self.target)
            .version(self.version);
        self.headers
            .iter()
            .fold(builder, |builder, (name, value)| {
                builder.header(*name, value)
            })
            .body(())
            .unwrap()
            .into_parts()
            .0
    }
}

fn bearer_of(token: &Token) -> String {
    format!("Bearer {}", token.expose_hex_for_test())
}

fn api_get(run: &Run, target: &str) -> Req {
    Req::new(Method::GET, target)
        .with("authorization", &bearer_of(&run.token))
        .with("tender-nonce", NONCE_HEX)
}

fn api_post(run: &Run, target: &str) -> Req {
    Req::new(Method::POST, target)
        .with("origin", ORIGIN_VALUE)
        .with("authorization", &bearer_of(&run.token))
        .with("tender-nonce", NONCE_HEX)
}

fn new_invoice(run: &Run) -> Req {
    api_post(run, "/api/invoices").with("content-type", "application/json")
}

fn exchange() -> Req {
    Req::new(Method::POST, "/session")
        .with("origin", ORIGIN_VALUE)
        .with("tender-nonce", NONCE_HEX)
        .with("content-type", "application/json")
}

fn events(run: &Run) -> Req {
    Req::new(
        Method::GET,
        &format!("/api/events?ticket={}", run.ticket.expose_hex_for_test()),
    )
}

fn admitted(run: &mut Run, req: &Req) -> Admission {
    admit(&req.parts(), &mut run.credentials, &config(), run.now)
}

fn admitted_with(run: &mut Run, req: impl FnOnce(&Run) -> Req) -> Admission {
    let req = req(run);
    admitted(run, &req)
}

/// The refusal of `req`, and whether it is signed.
fn refused(run: &mut Run, req: &Req) -> (Refusal, bool) {
    match admitted(run, req) {
        Admission::Refuse { refusal, signing } => (refusal, signing.is_some()),
        other => panic!("admitted: {other:?}"),
    }
}

fn nonce() -> Nonce {
    Nonce::from_hex(NONCE_HEX.as_bytes()).unwrap()
}

#[test]
fn port_80_is_refused_and_0_lets_the_system_pick() {
    assert!(matches!("80".parse::<Port>(), Err(PortError::Default)));
    assert_eq!("0".parse::<Port>().unwrap().get(), 0);
    assert_eq!("8080".parse::<Port>().unwrap().get(), 8080);
    assert!(matches!(
        "eighty".parse::<Port>(),
        Err(PortError::NotAPort { .. })
    ));
    assert!(matches!(
        Config::new(80, false, ASSETS),
        Err(PortError::Default)
    ));
    assert!(matches!(
        Config::new(0, false, ASSETS),
        Err(PortError::Unbound)
    ));
}

#[test]
fn a_request_that_passes_every_check_reaches_its_route_signed_under_its_session() {
    let mut run = run();
    let target = format!("/api/invoices/{}", hash());
    let Admission::Forward { route, signing } =
        admitted_with(&mut run, |run| api_get(run, &target))
    else {
        panic!("not forwarded");
    };
    assert_eq!(route.daemon_path(), format!("/invoices/{}", hash()));
    assert_eq!(route.method(), Method::GET);
    assert_eq!(signing.key, run.key);
    assert_eq!(signing.nonce, nonce());
    let target = format!("/api/payments/{}", hash());
    let Admission::Forward { route, .. } = admitted_with(&mut run, |run| api_get(run, &target))
    else {
        panic!("not forwarded");
    };
    assert!(matches!(route, Route::Payment(_)));
    assert_eq!(route.daemon_path(), format!("/payments/{}", hash()));
    for (target, path) in [
        ("/api/node", "/node"),
        ("/api/balance", "/balance"),
        ("/api/channels", "/channels"),
    ] {
        let Admission::Forward { route, .. } = admitted_with(&mut run, |run| api_get(run, target))
        else {
            panic!("{target} not forwarded");
        };
        assert_eq!(route.daemon_path(), path);
    }
    let Admission::Forward { route, .. } = admitted_with(&mut run, new_invoice) else {
        panic!("not forwarded");
    };
    assert_eq!(
        (route.clone(), route.takes_body()),
        (Route::NewInvoice, true)
    );
    let Admission::Forward { route, .. } =
        admitted_with(&mut run, |run| api_post(run, "/api/addresses"))
    else {
        panic!("not forwarded");
    };
    assert_eq!(
        (route.clone(), route.takes_body()),
        (Route::NewAddress, false)
    );
}

#[test]
fn activity_is_forwarded_with_its_cursor_or_none() {
    let mut run = run();
    for (target, cursor, path) in [
        ("/api/activity", None, "/activity"),
        (
            "/api/activity?cursor=abc",
            Some("abc"),
            "/activity?cursor=abc",
        ),
    ] {
        let Admission::Forward { route, signing } =
            admitted_with(&mut run, |run| api_get(run, target))
        else {
            panic!("{target} not forwarded");
        };
        assert_eq!(route, Route::Activity(cursor.map(str::to_string)));
        assert_eq!(route.daemon_path(), path);
        assert_eq!((route.method(), route.takes_body()), (Method::GET, false));
        assert_eq!(signing.key, run.key);
        assert_eq!(signing.nonce, nonce());
    }
}

#[test]
fn activity_takes_no_query_but_one_cursor() {
    let mut run = run();
    for query in [
        "?",
        "?cursor=",
        "?cursor=a&b=1",
        "?cursor=a&cursor=b",
        "?cursor=a&",
        "?other=1",
        "?b=1&cursor=a",
    ] {
        let req = api_get(&run, &format!("/api/activity{query}"));
        assert_eq!(
            refused(&mut run, &req),
            (Refusal::NotFound, false),
            "{query}"
        );
    }
}

#[test]
fn activity_takes_only_get_from_a_session_of_the_bridges_origin_with_a_nonce() {
    let mut run = run();
    let post = api_post(&run, "/api/activity");
    assert_eq!(
        refused(&mut run, &post),
        (Refusal::MethodNotAllowed { allow: "GET" }, false)
    );
    let get = api_get(&run, "/api/activity");
    for (req, refusal) in [
        (get.clone().without("authorization"), Refusal::Unauthorized),
        (
            get.clone().set("authorization", &bearer_of(&run.closed)),
            Refusal::Unauthorized,
        ),
        (get.clone().without("tender-nonce"), Refusal::BadNonce),
        (
            get.clone().with("origin", "http://127.0.0.1:1"),
            Refusal::WrongOrigin,
        ),
    ] {
        assert_eq!(refused(&mut run, &req), (refusal, false), "{refusal:?}");
    }
}

#[test]
fn the_page_and_the_exchange_need_no_session() {
    let mut run = run();
    assert!(matches!(
        admitted(&mut run, &Req::new(Method::GET, "/app.js")),
        Admission::Serve(Asset {
            path: "/app.js",
            ..
        })
    ));
    assert!(matches!(
        admitted(&mut run, &Req::new(Method::HEAD, "/")),
        Admission::Serve(Asset { path: "/", .. })
    ));
    let Admission::Exchange { nonce: sent } = admitted(&mut run, &exchange()) else {
        panic!("not an exchange");
    };
    assert_eq!(sent, nonce());
}

#[test]
fn an_event_stream_spends_its_ticket_once() {
    let mut run = run();
    let req = events(&run);
    assert!(matches!(
        admitted(&mut run, &req),
        Admission::Stream { session } if session == SessionNumber::for_test(2)
    ));
    assert_eq!(refused(&mut run, &req), (Refusal::Unauthorized, false));
}

#[test]
fn a_ticket_is_issued_to_the_session_signed_and_opens_its_stream() {
    let mut run = run();
    let Admission::Ticket { session, signing } =
        admitted_with(&mut run, |run| api_post(run, "/api/events/ticket"))
    else {
        panic!("no ticket");
    };
    assert_eq!(session, SessionNumber::for_test(2));
    let body = run
        .credentials
        .ticket(session, run.now, Fresh(ISSUED))
        .unwrap();
    assert_eq!(
        body.as_bytes(),
        format!(r#"{{"ticket":"{}"}}"#, "77".repeat(32)).as_bytes()
    );
    assert_eq!(format!("{body:?}"), "SecretBody(<redacted>)");
    assert_eq!(signing.key, run.key);
    let stream = Req::new(
        Method::GET,
        &format!("/api/events?ticket={}", "77".repeat(32)),
    );
    assert!(matches!(
        admitted(&mut run, &stream),
        Admission::Stream { session } if session == SessionNumber::for_test(2)
    ));
}

#[test]
fn a_stream_admitted_before_its_session_closes_can_tell_it_closed() {
    let mut run = run();
    let req = events(&run);
    let Admission::Stream { session } = admitted(&mut run, &req) else {
        panic!("no stream");
    };
    assert!(run.credentials.is_open(session));
    let second = link_id(&config(), &Code::new([2; 32]));
    run.credentials.exchange(
        &config(),
        &second,
        run.now,
        Fresh([10; 32]),
        Fresh([11; 32]),
    );
    assert!(!run.credentials.is_open(session));
}

#[test]
fn row_0_refuses_another_version_and_a_target_that_is_not_a_path() {
    let mut run = run();
    let old = Req {
        version: Version::HTTP_10,
        ..Req::new(Method::GET, "/")
    };
    assert_eq!(refused(&mut run, &old), (Refusal::BadRequestLine, false));
    let absolute = Req::new(Method::GET, "http://127.0.0.1:4321/");
    assert_eq!(
        refused(&mut run, &absolute),
        (Refusal::BadRequestLine, false)
    );
    let asterisk = Req::new(Method::OPTIONS, "*");
    assert_eq!(
        refused(&mut run, &asterisk),
        (Refusal::BadRequestLine, false)
    );
}

#[test]
fn a_fragment_is_gone_before_admission_as_the_http_parser_drops_it() {
    let mut run = run();
    let req = api_get(&run, "/api/node#x");
    assert_eq!(req.parts().uri, "/api/node");
    assert!(matches!(
        admitted(&mut run, &req),
        Admission::Forward {
            route: Route::Node,
            ..
        }
    ));
}

#[test]
fn row_1_refuses_a_host_other_than_the_bridges_and_a_repeated_one() {
    let mut run = run();
    for host in [
        "rebind.example:4321",
        "127.0.0.1",
        "localhost:4321",
        "127.0.0.1:1",
    ] {
        let req = Req::new(Method::GET, "/").set("host", host);
        assert_eq!(
            refused(&mut run, &req),
            (Refusal::WrongHost, false),
            "{host}"
        );
    }
    let repeated = Req::new(Method::GET, "/").with("host", HOST_VALUE);
    assert_eq!(refused(&mut run, &repeated), (Refusal::WrongHost, false));
    let missing = Req::new(Method::GET, "/").without("host");
    assert_eq!(refused(&mut run, &missing), (Refusal::WrongHost, false));
}

#[test]
fn row_2_refuses_another_origin_and_a_repeated_one() {
    let mut run = run();
    for origin in [
        "http://127.0.0.1:1",
        "null",
        "http://localhost:4321",
        "https://127.0.0.1:4321",
    ] {
        let req = Req::new(Method::GET, "/").with("origin", origin);
        assert_eq!(
            refused(&mut run, &req),
            (Refusal::WrongOrigin, false),
            "{origin}"
        );
    }
    let repeated = exchange().with("origin", ORIGIN_VALUE);
    assert_eq!(refused(&mut run, &repeated), (Refusal::WrongOrigin, false));
}

#[test]
fn row_3_refuses_a_method_other_than_get_or_head_without_origin() {
    let mut run = run();
    assert_eq!(
        refused(&mut run, &exchange().without("origin")),
        (Refusal::NoOrigin, false)
    );
    let req = api_post(&run, "/api/addresses").without("origin");
    assert_eq!(refused(&mut run, &req), (Refusal::NoOrigin, false));
}

#[test]
fn row_4_refuses_a_cross_site_request_and_none_but_on_navigating_to_the_page() {
    let mut run = run();
    for site in ["cross-site", "same-site"] {
        let req = Req::new(Method::GET, "/").with("sec-fetch-site", site);
        assert_eq!(
            refused(&mut run, &req),
            (Refusal::CrossSite, false),
            "{site}"
        );
    }
    let navigate = Req::new(Method::GET, "/")
        .with("sec-fetch-site", "none")
        .with("sec-fetch-mode", "navigate");
    assert!(matches!(
        admitted(&mut run, &navigate),
        Admission::Serve(Asset { path: "/", .. })
    ));
    let no_mode = Req::new(Method::GET, "/").with("sec-fetch-site", "none");
    assert_eq!(refused(&mut run, &no_mode), (Refusal::CrossSite, false));
    let other_asset = Req::new(Method::GET, "/app.js")
        .with("sec-fetch-site", "none")
        .with("sec-fetch-mode", "navigate");
    assert_eq!(refused(&mut run, &other_asset), (Refusal::CrossSite, false));
    let head = Req {
        method: Method::HEAD,
        ..navigate.clone()
    };
    assert_eq!(refused(&mut run, &head), (Refusal::CrossSite, false));
    let repeated = Req::new(Method::GET, "/")
        .with("sec-fetch-site", "same-origin")
        .with("sec-fetch-site", "same-origin");
    assert_eq!(refused(&mut run, &repeated), (Refusal::CrossSite, false));
    let same = api_get(&run, "/api/node").with("sec-fetch-site", "same-origin");
    assert!(matches!(
        admitted(&mut run, &same),
        Admission::Forward { .. }
    ));
}

#[test]
fn row_5_refuses_every_preflight_with_the_paths_methods() {
    let mut run = run();
    let req = Req::new(Method::OPTIONS, "/api/invoices").with("origin", ORIGIN_VALUE);
    assert_eq!(
        refused(&mut run, &req),
        (Refusal::Preflight { allow: "POST" }, false)
    );
    let unknown = Req::new(Method::OPTIONS, "/nothing").with("origin", ORIGIN_VALUE);
    assert_eq!(
        refused(&mut run, &unknown),
        (Refusal::Preflight { allow: "" }, false)
    );
    assert_eq!(Refusal::Preflight { allow: "" }.allow(), Some(""));
}

#[test]
fn row_6_refuses_a_path_it_does_not_serve_and_a_method_its_path_does_not_take() {
    let mut run = run();
    for target in [
        "/nothing",
        "/api/payments",
        "/api/onchain-payments",
        "/openapi.json",
        "/api/node/",
        "/api/invoices/",
        "/api/../api/node",
        "/API/node",
        "/node",
    ] {
        let req = api_get(&run, target);
        assert_eq!(
            refused(&mut run, &req),
            (Refusal::NotFound, false),
            "{target}"
        );
    }
    let send = api_post(&run, "/api/payments").with("content-type", "application/json");
    assert_eq!(refused(&mut run, &send), (Refusal::NotFound, false));
    let list = api_get(&run, "/api/invoices");
    assert_eq!(
        refused(&mut run, &list),
        (Refusal::MethodNotAllowed { allow: "POST" }, false)
    );
    let post_node = api_post(&run, "/api/node");
    assert_eq!(
        refused(&mut run, &post_node),
        (Refusal::MethodNotAllowed { allow: "GET" }, false)
    );
    let post_page = Req::new(Method::POST, "/").with("origin", ORIGIN_VALUE);
    assert_eq!(
        refused(&mut run, &post_page),
        (Refusal::MethodNotAllowed { allow: "GET, HEAD" }, false)
    );
    assert_eq!(
        Refusal::MethodNotAllowed { allow: "GET" }.status(),
        StatusCode::METHOD_NOT_ALLOWED
    );
}

#[test]
fn row_6_refuses_a_query_but_the_event_streams_ticket_and_activitys_cursor() {
    let mut run = run();
    for target in [
        "/?x=1",
        "/?",
        "/app.js?v=2",
        "/api/node?a",
        "/api/activity?ticket=a",
    ] {
        let req = Req::new(Method::GET, target);
        assert_eq!(
            refused(&mut run, &req),
            (Refusal::NotFound, false),
            "{target}"
        );
    }
    for query in ["?", "?x=1", "?tickets=", "?x=1&ticket="] {
        let req = Req::new(Method::GET, &format!("/api/events{query}"));
        assert_eq!(
            refused(&mut run, &req),
            (Refusal::NotFound, false),
            "{query}"
        );
    }
    let extra = Req::new(
        Method::GET,
        &format!(
            "/api/events?ticket={}&x=1",
            run.ticket.expose_hex_for_test()
        ),
    );
    assert_eq!(refused(&mut run, &extra), (Refusal::NotFound, false));
}

#[test]
fn row_6_checks_the_method_before_the_query() {
    let mut run = run();
    let exchange_query = Req::new(Method::GET, "/session?x");
    assert_eq!(
        refused(&mut run, &exchange_query),
        (Refusal::MethodNotAllowed { allow: "POST" }, false)
    );
    let node_query = api_post(&run, "/api/node?x");
    assert_eq!(
        refused(&mut run, &node_query),
        (Refusal::MethodNotAllowed { allow: "GET" }, false)
    );
}

#[test]
fn row_6_matches_the_bridges_routes_before_the_pages_files() {
    const SHADOWING: &[Asset] = &[
        Asset {
            path: "/api/node",
            content_type: "text/html",
            body: b"",
        },
        Asset {
            path: "/session",
            content_type: "text/html",
            body: b"",
        },
    ];
    let mut run = run();
    let config = Config::new(PORT, false, SHADOWING).unwrap();
    let mut admit_with = |req: Req| admit(&req.parts(), &mut run.credentials, &config, run.now);
    assert!(matches!(
        admit_with(Req::new(Method::GET, "/api/node")),
        Admission::Refuse {
            refusal: Refusal::Unauthorized,
            ..
        }
    ));
    assert!(matches!(
        admit_with(Req::new(Method::GET, "/session")),
        Admission::Refuse {
            refusal: Refusal::MethodNotAllowed { allow: "POST" },
            ..
        }
    ));
}

#[test]
fn row_7_refuses_an_event_stream_without_a_live_ticket_with_its_challenge() {
    let mut run = run();
    for query in [
        String::new(),
        "?ticket=".to_string(),
        "?ticket=AB".to_string(),
        format!("?ticket={}", "9a".repeat(32).to_uppercase()),
        format!("?ticket={}", "ee".repeat(32)),
    ] {
        let req = Req::new(Method::GET, &format!("/api/events{query}"));
        assert_eq!(
            refused(&mut run, &req),
            (Refusal::Unauthorized, false),
            "{query}"
        );
    }
}

#[test]
fn row_7_refuses_a_missing_wrong_closed_or_repeated_credential_with_its_challenge() {
    let mut run = run();
    let cases = [
        api_get(&run, "/api/node").without("authorization"),
        api_get(&run, "/api/node").set("authorization", &bearer_of(&Token::new([0xee; 32]))),
        api_get(&run, "/api/node").set("authorization", &bearer_of(&run.closed)),
        api_get(&run, "/api/node").with("authorization", &bearer_of(&run.token)),
        api_get(&run, "/api/node").set("authorization", &run.token.expose_hex_for_test()),
        api_get(&run, "/api/node").set(
            "authorization",
            &format!("Basic {}", run.token.expose_hex_for_test()),
        ),
        api_get(&run, "/api/node").set(
            "authorization",
            &bearer_of(&run.token)
                .to_uppercase()
                .replace("BEARER", "Bearer"),
        ),
    ];
    for req in &cases {
        assert_eq!(
            refused(&mut run, req),
            (Refusal::Unauthorized, false),
            "{req:?}"
        );
    }
    let unknown = Req::new(
        Method::GET,
        &format!("/api/events?ticket={}", "ee".repeat(32)),
    );
    assert_eq!(refused(&mut run, &unknown), (Refusal::Unauthorized, false));
    let lower = api_get(&run, "/api/node").set(
        "authorization",
        &format!("bearer {}", run.token.expose_hex_for_test()),
    );
    assert!(matches!(
        admitted(&mut run, &lower),
        Admission::Forward { .. }
    ));
    assert_eq!(
        Refusal::Unauthorized.challenge(),
        Some(r#"Bearer realm="tender-web""#)
    );
}

#[test]
fn a_ticket_past_30_s_is_refused() {
    let mut run = run();
    let req = events(&run);
    run.now += Duration::from_secs(30);
    assert_eq!(refused(&mut run, &req), (Refusal::Unauthorized, false));
}

const SENDS: [(&str, &str); 9] = [
    (
        "/api/channels/abababababababababababababababababababababababababababababababab/close",
        "/channels/abababababababababababababababababababababababababababababababab/close",
    ),
    ("/api/lnurl-invoices", "/lnurl-invoices"),
    ("/api/onchain-payments", "/onchain-payments"),
    (
        "/api/onchain-payments/preflight",
        "/onchain-payments/preflight",
    ),
    (
        "/api/onchain-payments/preflight-tiers",
        "/onchain-payments/preflight-tiers",
    ),
    (
        "/api/onchain-payments/abababababababababababababababababababababababababababababababab/bump",
        "/onchain-payments/abababababababababababababababababababababababababababababababab/bump",
    ),
    ("/api/payments", "/payments"),
    ("/api/payments/estimate-fee", "/payments/estimate-fee"),
    ("/api/payments/preflight", "/payments/preflight"),
];

fn send_request(run: &Run, target: &str) -> Req {
    api_post(run, target).with("content-type", "application/json")
}

#[test]
fn without_allow_send_no_route_of_a_send_exists_for_any_method() {
    let mut run = run();
    for (target, _) in SENDS {
        for req in [
            send_request(&run, target),
            api_get(&run, target),
            send_request(&run, target).without("authorization"),
        ] {
            assert_eq!(
                refused(&mut run, &req),
                (Refusal::NotFound, false),
                "{req:?}"
            );
        }
        let preflight = Req::new(Method::OPTIONS, target).with("origin", ORIGIN_VALUE);
        assert_eq!(
            refused(&mut run, &preflight),
            (Refusal::Preflight { allow: "" }, false),
            "{target}"
        );
    }
}

#[test]
fn with_allow_send_a_route_of_a_send_takes_a_sessions_json_post_alone() {
    let mut run = run();
    let config = config_allowing(true);
    let mut admit_with = |req: &Req| admit(&req.parts(), &mut run.credentials, &config, run.now);
    let token = bearer_of(&run.token);
    let post = |target: &str| {
        Req::new(Method::POST, target)
            .with("origin", ORIGIN_VALUE)
            .with("authorization", &token)
            .with("tender-nonce", NONCE_HEX)
            .with("content-type", "application/json")
    };
    for (target, daemon) in SENDS {
        let Admission::Forward { route, .. } = admit_with(&post(target)) else {
            panic!("{target} was not forwarded");
        };
        assert_eq!(
            (route.method(), route.daemon_path(), route.takes_body()),
            (Method::POST, daemon.to_string(), true)
        );
        for (req, want) in [
            (post(target).without("authorization"), Refusal::Unauthorized),
            (
                post(target).set("authorization", &bearer_of(&Token::new([0xee; 32]))),
                Refusal::Unauthorized,
            ),
            (
                post(target).set("origin", "http://127.0.0.1:1"),
                Refusal::WrongOrigin,
            ),
            (post(target).without("origin"), Refusal::NoOrigin),
            (post(target).without("tender-nonce"), Refusal::BadNonce),
            (
                post(target).set("content-type", "text/plain"),
                Refusal::NotJson,
            ),
            (post(&format!("{target}?x=1")), Refusal::NotFound),
            (
                Req::new(Method::GET, target).with("authorization", &token),
                Refusal::MethodNotAllowed { allow: "POST" },
            ),
        ] {
            let Admission::Refuse { refusal, .. } = admit_with(&req) else {
                panic!("admitted: {req:?}");
            };
            assert_eq!(refusal, want, "{req:?}");
        }
    }
}

#[test]
fn an_onchain_send_is_read_with_or_without_allow_send() {
    let mut run = run();
    let target = format!("/api/onchain-payments/{}", hash());
    for allow_send in [false, true] {
        let config = config_allowing(allow_send);
        let req = api_get(&run, &target);
        let Admission::Forward { route, signing } =
            admit(&req.parts(), &mut run.credentials, &config, run.now)
        else {
            panic!("not forwarded with allow_send {allow_send}");
        };
        assert_eq!(
            (route.method(), route.daemon_path(), route.takes_body()),
            (Method::GET, format!("/onchain-payments/{}", hash()), false)
        );
        assert_eq!(signing.key, run.key);
        let preflight = Req::new(Method::OPTIONS, &target).with("origin", ORIGIN_VALUE);
        assert!(matches!(
            admit(&preflight.parts(), &mut run.credentials, &config, run.now),
            Admission::Refuse {
                refusal: Refusal::Preflight { allow: "GET" },
                signing: None,
            }
        ));
        let post = send_request(&run, &target);
        assert!(matches!(
            admit(&post.parts(), &mut run.credentials, &config, run.now),
            Admission::Refuse {
                refusal: Refusal::MethodNotAllowed { allow: "GET" },
                signing: None,
            }
        ));
    }
}

#[test]
fn without_allow_send_an_invalid_bump_id_is_unserved_and_unsigned() {
    let mut run = run();
    let config = config_allowing(false);
    let upper = hash().to_ascii_uppercase();
    for bad in ["not-hex", upper.as_str()] {
        let target = format!("/api/onchain-payments/{bad}/bump");
        let post = send_request(&run, &target);
        assert!(
            matches!(
                admit(&post.parts(), &mut run.credentials, &config, run.now),
                Admission::Refuse {
                    refusal: Refusal::NotFound,
                    signing: None,
                }
            ),
            "POST {target}"
        );
        let get = api_get(&run, &target);
        assert!(
            matches!(
                admit(&get.parts(), &mut run.credentials, &config, run.now),
                Admission::Refuse {
                    refusal: Refusal::NotFound,
                    signing: None,
                }
            ),
            "GET {target}"
        );
        let preflight = Req::new(Method::OPTIONS, &target).with("origin", ORIGIN_VALUE);
        assert!(
            matches!(
                admit(&preflight.parts(), &mut run.credentials, &config, run.now),
                Admission::Refuse {
                    refusal: Refusal::Preflight { allow: "" },
                    signing: None,
                }
            ),
            "OPTIONS {target}"
        );
    }
}

#[test]
fn without_allow_send_an_invalid_channel_id_is_unserved_and_unsigned() {
    let mut run = run();
    let upper = hash().to_ascii_uppercase();
    for bad in ["not-hex", upper.as_str()] {
        let target = format!("/api/channels/{bad}/close");
        for req in [send_request(&run, &target), api_get(&run, &target)] {
            assert_eq!(
                refused(&mut run, &req),
                (Refusal::NotFound, false),
                "{req:?}"
            );
        }
        let preflight = Req::new(Method::OPTIONS, &target).with("origin", ORIGIN_VALUE);
        assert_eq!(
            refused(&mut run, &preflight),
            (Refusal::Preflight { allow: "" }, false),
            "{target}"
        );
    }
}

#[test]
fn a_channel_path_of_the_wrong_shape_names_no_route() {
    let mut run = run();
    let hash = hash();
    for allow_send in [false, true] {
        let config = config_allowing(allow_send);
        for target in [
            "/api/channels/".to_string(),
            "/api/channels//close".to_string(),
            "/api/channels/close".to_string(),
            format!("/api/channels/{hash}"),
            format!("/api/channels/{hash}/close/"),
            format!("/api/channels/{hash}/x/close"),
        ] {
            let req = send_request(&run, &target);
            assert!(
                matches!(
                    admit(&req.parts(), &mut run.credentials, &config, run.now),
                    Admission::Refuse {
                        refusal: Refusal::NotFound,
                        signing: None,
                    }
                ),
                "{target} with allow_send {allow_send}"
            );
        }
    }
}

#[test]
fn an_onchain_path_of_the_wrong_shape_names_no_route() {
    let mut run = run();
    let hash = hash();
    for allow_send in [false, true] {
        let config = config_allowing(allow_send);
        for target in [
            "/api/onchain-payments/".to_string(),
            "/api/onchain-payments//bump".to_string(),
            format!("/api/onchain-payments/{hash}/"),
            format!("/api/onchain-payments/{hash}/bump/"),
            format!("/api/onchain-payments/{hash}/bump/extra"),
            format!("/api/onchain-payments/{hash}/other"),
            format!("/api/onchain-payments/{hash}/x/bump"),
        ] {
            let req = send_request(&run, &target);
            assert!(
                matches!(
                    admit(&req.parts(), &mut run.credentials, &config, run.now),
                    Admission::Refuse {
                        refusal: Refusal::NotFound,
                        signing: None,
                    }
                ),
                "{target} with allow_send {allow_send}"
            );
        }
        // `bump` with no id is a read of the send named `bump`, which is not an id.
        let req = api_get(&run, "/api/onchain-payments/bump");
        assert!(matches!(
            admit(&req.parts(), &mut run.credentials, &config, run.now),
            Admission::Refuse {
                refusal: Refusal::BadPath,
                signing: Some(_),
            }
        ));
        let post = send_request(&run, "/api/onchain-payments/bump");
        assert!(matches!(
            admit(&post.parts(), &mut run.credentials, &config, run.now),
            Admission::Refuse {
                refusal: Refusal::MethodNotAllowed { allow: "GET" },
                signing: None,
            }
        ));
    }
}

#[test]
fn row_8_refuses_a_missing_repeated_uppercase_or_short_nonce_unsigned() {
    let mut run = run();
    for req in [
        api_get(&run, "/api/node").without("tender-nonce"),
        api_get(&run, "/api/node").with("tender-nonce", NONCE_HEX),
        api_get(&run, "/api/node").set("tender-nonce", &NONCE_HEX.to_uppercase()),
        api_get(&run, "/api/node").set("tender-nonce", NONCE_HEX.get(..30).unwrap()),
        exchange().without("tender-nonce"),
    ] {
        assert_eq!(
            refused(&mut run, &req),
            (Refusal::BadNonce, false),
            "{req:?}"
        );
    }
}

#[test]
fn row_9_refuses_a_body_that_is_not_json_and_one_where_the_route_takes_none_signed() {
    let mut run = run();
    for req in [
        new_invoice(&run).set("content-type", "text/plain"),
        new_invoice(&run).without("content-type"),
        new_invoice(&run).with("content-type", "application/json"),
    ] {
        assert_eq!(refused(&mut run, &req), (Refusal::NotJson, true), "{req:?}");
    }
    for req in [
        api_post(&run, "/api/addresses").with("content-length", "2"),
        api_post(&run, "/api/addresses").with("transfer-encoding", "chunked"),
        api_post(&run, "/api/events/ticket").with("content-length", "1"),
    ] {
        assert_eq!(
            refused(&mut run, &req),
            (Refusal::UnexpectedBody, true),
            "{req:?}"
        );
    }
    let empty = api_post(&run, "/api/addresses").with("content-length", "0");
    assert!(matches!(
        admitted(&mut run, &empty),
        Admission::Forward { .. }
    ));
    let exchange_text = exchange().set("content-type", "text/plain");
    assert_eq!(refused(&mut run, &exchange_text), (Refusal::NotJson, false));
    let exchange_bearer = exchange_text.with("authorization", &bearer_of(&run.token));
    assert_eq!(
        refused(&mut run, &exchange_bearer),
        (Refusal::NotJson, false)
    );
}

#[test]
fn row_9_refuses_any_body_on_a_get_or_head_signed_only_on_an_api_route() {
    let mut run = run();
    for body in [("content-length", "1"), ("transfer-encoding", "chunked")] {
        let node = api_get(&run, "/api/node").with(body.0, body.1);
        assert_eq!(
            refused(&mut run, &node),
            (Refusal::UnexpectedBody, true),
            "{body:?}"
        );
        for req in [
            Req::new(Method::GET, "/"),
            Req::new(Method::HEAD, "/"),
            Req::new(Method::GET, "/app.js"),
            events(&run),
        ] {
            let req = req.with(body.0, body.1);
            assert_eq!(
                refused(&mut run, &req),
                (Refusal::UnexpectedBody, false),
                "{req:?}"
            );
        }
    }
    let empty = api_get(&run, "/api/node").with("content-length", "0");
    assert!(matches!(
        admitted(&mut run, &empty),
        Admission::Forward { .. }
    ));
}

#[test]
fn a_repeated_content_length_is_refused_at_the_first_check_that_reads_it() {
    let mut run = run();
    let twice = |req: Req| req.with("content-length", "2").with("content-length", "2");
    for (req, want) in [
        (twice(new_invoice(&run)), (Refusal::TooLarge, true)),
        (twice(exchange()), (Refusal::TooLarge, false)),
        (
            twice(api_post(&run, "/api/addresses")),
            (Refusal::UnexpectedBody, true),
        ),
        (
            twice(Req::new(Method::GET, "/")),
            (Refusal::UnexpectedBody, false),
        ),
    ] {
        assert_eq!(refused(&mut run, &req), want, "{req:?}");
    }
}

#[test]
fn row_10_refuses_a_declared_body_over_64_kib() {
    let mut run = run();
    let over = new_invoice(&run).with("content-length", "65537");
    assert_eq!(refused(&mut run, &over), (Refusal::TooLarge, true));
    let at = new_invoice(&run).with("content-length", "65536");
    assert!(matches!(admitted(&mut run, &at), Admission::Forward { .. }));
    let exchange_over = exchange().with("content-length", "65537");
    assert_eq!(
        refused(&mut run, &exchange_over),
        (Refusal::TooLarge, false)
    );
    let exchange_bearer = exchange_over.with("authorization", &bearer_of(&run.token));
    assert_eq!(
        refused(&mut run, &exchange_bearer),
        (Refusal::TooLarge, false)
    );
    for length in ["+5", "-1", " 5", "0x10", "5 "] {
        let req = new_invoice(&run).with("content-length", length);
        assert_eq!(
            refused(&mut run, &req),
            (Refusal::TooLarge, true),
            "{length}"
        );
    }
}

#[test]
fn row_11_refuses_a_path_parameter_that_is_not_64_lowercase_hex_digits_without_decoding_it() {
    let mut run = run();
    for parameter in [
        hash().to_uppercase(),
        HASH.get(2..).unwrap().to_string(),
        format!("{}0", hash()),
        format!("%30{}", hash().get(1..).unwrap()),
        format!("{}%37", hash().get(..62).unwrap()),
    ] {
        for prefix in ["/api/invoices/", "/api/onchain-payments/", "/api/payments/"] {
            let req = api_get(&run, &format!("{prefix}{parameter}"));
            assert_eq!(refused(&mut run, &req), (Refusal::BadPath, true), "{req:?}");
        }
        let config = config_allowing(true);
        for target in [
            format!("/api/onchain-payments/{parameter}/bump"),
            format!("/api/channels/{parameter}/close"),
        ] {
            let req = send_request(&run, &target);
            assert!(
                matches!(
                    admit(&req.parts(), &mut run.credentials, &config, run.now),
                    Admission::Refuse {
                        refusal: Refusal::BadPath,
                        signing: Some(_),
                    }
                ),
                "{req:?}"
            );
        }
    }
}

#[test]
fn a_daemons_location_moves_under_api_only_when_it_names_a_forwarded_read() {
    let hash = hash();
    assert_eq!(
        bridge_location(&format!("/invoices/{hash}")),
        Some(format!("/api/invoices/{hash}"))
    );
    assert_eq!(
        bridge_location(&format!("/payments/{hash}")),
        Some(format!("/api/payments/{hash}"))
    );
    assert_eq!(bridge_location("/node"), Some("/api/node".to_string()));
    assert_eq!(
        bridge_location("/activity"),
        Some("/api/activity".to_string())
    );
    assert_eq!(
        bridge_location(&format!("/onchain-payments/{hash}")),
        Some(format!("/api/onchain-payments/{hash}"))
    );
    for location in [
        "/onchain-payments".to_string(),
        format!("/onchain-payments/{}", hash.to_uppercase()),
        format!("/onchain-payments/{hash}/bump"),
        format!("/channels/{hash}/close"),
        format!("/invoices/{}", hash.to_uppercase()),
        format!("/invoices/{hash}?x=1"),
        "/invoices".to_string(),
        "/events".to_string(),
        "/addresses".to_string(),
        "/activity?cursor=abc".to_string(),
        "https://example.com/node".to_string(),
        "node".to_string(),
        String::new(),
    ] {
        assert_eq!(bridge_location(&location), None, "{location}");
    }
}

#[test]
fn an_exchange_body_is_an_id_of_64_lowercase_hex_digits() {
    let id = "4a".repeat(32);
    assert!(exchange_id(format!(r#"{{"id":"{id}"}}"#).as_bytes()).is_ok());
    for body in [
        String::new(),
        "{".to_string(),
        "{}".to_string(),
        r#"{"id":7}"#.to_string(),
        format!(r#"{{"id":"{}"}}"#, id.to_uppercase()),
        format!(r#"{{"id":"{}"}}"#, id.get(..62).unwrap()),
        format!(r#"{{"id":"{id}","code":"{id}"}}"#),
    ] {
        assert_eq!(
            exchange_id(body.as_bytes()).unwrap_err(),
            Refusal::BadSession,
            "{body}"
        );
    }
}

#[test]
fn each_refusal_has_its_status_and_a_problem_type_of_its_own() {
    let all = [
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
        Refusal::Preflight { allow: "" },
        Refusal::TooLarge,
        Refusal::Unauthorized,
        Refusal::UnexpectedBody,
        Refusal::WrongHost,
        Refusal::WrongOrigin,
    ];
    let statuses: Vec<u16> = all
        .iter()
        .map(|refusal| refusal.status().as_u16())
        .collect();
    assert_eq!(
        statuses,
        [
            400, 400, 400, 400, 403, 401, 401, 405, 403, 404, 415, 405, 413, 401, 400, 403, 403
        ]
    );
    for refusal in all {
        assert_eq!(
            refusal.challenge(),
            (refusal.status() == StatusCode::UNAUTHORIZED)
                .then_some(r#"Bearer realm="tender-web""#),
            "{refusal:?}"
        );
    }
    assert!(
        all.iter()
            .all(|refusal| !refusal.title().is_empty() && refusal.detail().ends_with('.'))
    );
    let mut types: Vec<&str> = all.iter().map(|refusal| refusal.problem_type()).collect();
    assert!(types.iter().all(|kind| kind.starts_with("/problems/web-")));
    types.sort_unstable();
    types.dedup();
    assert_eq!(types.len(), all.len());
}

/// The requests the property draws from, one per resource.
#[derive(Clone, Copy, Debug)]
enum Kind {
    Activity,
    Addresses,
    Asset,
    Balance,
    BumpOnchainPayment,
    Channels,
    CloseChannel,
    EstimateRoutingFee,
    Events,
    Exchange,
    Invoice,
    Invoices,
    NewLnurlInvoice,
    NewOnchainPayment,
    NewPayment,
    Node,
    OnchainFeeEstimates,
    OnchainPayment,
    Page,
    Payment,
    PreflightOnchainTiers,
    PreflightSend,
    Ticket,
}

impl Kind {
    const ALL: [Self; 23] = [
        Self::Activity,
        Self::Addresses,
        Self::Asset,
        Self::Balance,
        Self::BumpOnchainPayment,
        Self::Channels,
        Self::CloseChannel,
        Self::EstimateRoutingFee,
        Self::Events,
        Self::Exchange,
        Self::Invoice,
        Self::Invoices,
        Self::NewLnurlInvoice,
        Self::NewOnchainPayment,
        Self::NewPayment,
        Self::Node,
        Self::OnchainFeeEstimates,
        Self::OnchainPayment,
        Self::Page,
        Self::Payment,
        Self::PreflightOnchainTiers,
        Self::PreflightSend,
        Self::Ticket,
    ];

    /// Whether it exists only with `--allow-send`.
    fn sends(self) -> bool {
        self.sends_by_post() || matches!(self, Self::OnchainFeeEstimates)
    }

    fn sends_by_post(self) -> bool {
        matches!(
            self,
            Self::BumpOnchainPayment
                | Self::CloseChannel
                | Self::EstimateRoutingFee
                | Self::NewLnurlInvoice
                | Self::NewOnchainPayment
                | Self::NewPayment
                | Self::PreflightOnchainTiers
                | Self::PreflightSend
        )
    }

    fn post(self) -> bool {
        self.sends_by_post()
            || matches!(
                self,
                Self::Addresses | Self::Exchange | Self::Invoices | Self::Ticket
            )
    }

    fn bearer(self) -> bool {
        !matches!(
            self,
            Self::Asset | Self::Events | Self::Exchange | Self::Page
        )
    }

    fn nonce(self) -> bool {
        !matches!(self, Self::Asset | Self::Events | Self::Page)
    }

    fn json(self) -> bool {
        self.sends_by_post() || matches!(self, Self::Exchange | Self::Invoices)
    }

    fn allow(self) -> &'static str {
        match self {
            Self::Asset | Self::Page => "GET, HEAD",
            _ if self.post() => "POST",
            _ => "GET",
        }
    }

    /// The daemon's path it is forwarded to, by spec 01's allowlist.
    fn daemon_path(self) -> Option<String> {
        match self {
            Self::Activity => Some("/activity?cursor=abc".to_string()),
            Self::Addresses => Some("/addresses".to_string()),
            Self::Asset | Self::Events | Self::Exchange | Self::Page | Self::Ticket => None,
            Self::Balance => Some("/balance".to_string()),
            Self::BumpOnchainPayment => Some(format!("/onchain-payments/{}/bump", hash())),
            Self::Channels => Some("/channels".to_string()),
            Self::CloseChannel => Some(format!("/channels/{}/close", hash())),
            Self::EstimateRoutingFee => Some("/payments/estimate-fee".to_string()),
            Self::Invoice => Some(format!("/invoices/{}", hash())),
            Self::Invoices => Some("/invoices".to_string()),
            Self::NewLnurlInvoice => Some("/lnurl-invoices".to_string()),
            Self::NewOnchainPayment => Some("/onchain-payments".to_string()),
            Self::NewPayment => Some("/payments".to_string()),
            Self::Node => Some("/node".to_string()),
            Self::OnchainFeeEstimates => Some("/onchain-fee-estimates".to_string()),
            Self::OnchainPayment => Some(format!("/onchain-payments/{}", hash())),
            Self::Payment => Some(format!("/payments/{}", hash())),
            Self::PreflightOnchainTiers => Some("/onchain-payments/preflight-tiers".to_string()),
            Self::PreflightSend => Some("/payments/preflight".to_string()),
        }
    }

    fn target(self, run: &Run, bad_parameter: bool) -> String {
        let parameter = if bad_parameter {
            hash().to_uppercase()
        } else {
            hash()
        };
        match self {
            Self::Activity => "/api/activity?cursor=abc".to_string(),
            Self::Addresses => "/api/addresses".to_string(),
            Self::Asset => "/app.js".to_string(),
            Self::Balance => "/api/balance".to_string(),
            Self::BumpOnchainPayment => format!("/api/onchain-payments/{parameter}/bump"),
            Self::Channels => "/api/channels".to_string(),
            Self::CloseChannel => format!("/api/channels/{parameter}/close"),
            Self::EstimateRoutingFee => "/api/payments/estimate-fee".to_string(),
            Self::Events => format!("/api/events?ticket={}", run.ticket.expose_hex_for_test()),
            Self::Exchange => "/session".to_string(),
            Self::Invoice => format!("/api/invoices/{parameter}"),
            Self::Invoices => "/api/invoices".to_string(),
            Self::NewLnurlInvoice => "/api/lnurl-invoices".to_string(),
            Self::NewOnchainPayment => "/api/onchain-payments".to_string(),
            Self::NewPayment => "/api/payments".to_string(),
            Self::Node => "/api/node".to_string(),
            Self::OnchainFeeEstimates => "/api/onchain-fee-estimates".to_string(),
            Self::OnchainPayment => format!("/api/onchain-payments/{parameter}"),
            Self::Page => "/".to_string(),
            Self::Payment => format!("/api/payments/{parameter}"),
            Self::PreflightOnchainTiers => "/api/onchain-payments/preflight-tiers".to_string(),
            Self::PreflightSend => "/api/payments/preflight".to_string(),
            Self::Ticket => "/api/events/ticket".to_string(),
        }
    }
}

const ROWS: usize = 12;

#[derive(Clone, Debug)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag is a dimension the property draws on its own"
)]
struct Case {
    kind: Kind,
    allow_send: bool,
    broken: [bool; ROWS],
    origin_on_get: bool,
    /// 0: no `Sec-Fetch-Site`; 1: `same-origin`; 2: `none` with `navigate`.
    site: u8,
    /// Row 7 broken by a closed token, or on the stream by no ticket.
    closed_token: bool,
    /// Row 6 broken by the method, not the path.
    wrong_method: bool,
    /// `HEAD` on the page's files.
    head: bool,
    /// Row 9 broken by `Transfer-Encoding`, not `Content-Length`, where a route takes no body.
    chunked: bool,
    extra: Vec<(u8, u8)>,
}

fn case() -> impl Strategy<Value = Case> {
    (
        prop::sample::select(Kind::ALL.to_vec()),
        prop::array::uniform12(prop::bool::weighted(0.15)),
        any::<bool>(),
        0_u8..3,
        any::<[bool; 5]>(),
        prop::collection::vec((0_u8..4, 0_u8..4), 0..3),
    )
        .prop_map(
            |(
                kind,
                broken,
                origin_on_get,
                site,
                [closed_token, wrong_method, head, chunked, allow_send],
                extra,
            )| {
                Case {
                    kind,
                    allow_send,
                    broken,
                    origin_on_get,
                    site,
                    closed_token,
                    wrong_method,
                    head,
                    chunked,
                    extra,
                }
            },
        )
}

impl Case {
    fn broken(&self, row: usize) -> bool {
        self.broken[row]
    }

    fn method(&self) -> Method {
        let kind = self.kind;
        if self.broken(5) {
            Method::OPTIONS
        } else if self.broken(6) && self.wrong_method {
            if kind.post() {
                Method::GET
            } else {
                Method::POST
            }
        } else if kind.post() {
            Method::POST
        } else if self.head && matches!(kind, Kind::Asset | Kind::Page) {
            Method::HEAD
        } else {
            Method::GET
        }
    }

    /// Whether row 6 is broken by a path the bridge does not serve.
    fn unknown_path(&self) -> bool {
        self.broken(6) && !self.wrong_method
    }

    /// Whether its path is one the bridge does not serve without `--allow-send`.
    fn gated(&self) -> bool {
        self.kind.sends() && !self.allow_send && !self.unknown_path()
    }

    fn safe(&self) -> bool {
        let method = self.method();
        method == Method::GET || method == Method::HEAD
    }
}

const EXTRA_NAMES: [&str; 4] = ["accept", "accept-language", "x-forwarded-for", "cookie"];
const EXTRA_VALUES: [&str; 4] = ["*/*", "en", "10.0.0.1", "a=b"];

fn build(case: &Case, run: &Run) -> Req {
    let kind = case.kind;
    let broken = |row: usize| case.broken(row);
    let target = if case.unknown_path() {
        "/api/nothing".to_string()
    } else {
        kind.target(run, broken(11))
    };
    let mut req = Req::new(case.method(), &target);
    if broken(0) {
        req.version = Version::HTTP_10;
    }
    if broken(1) {
        req = req.set("host", "127.0.0.1:1");
    }
    if broken(2) {
        req = req.with("origin", "http://127.0.0.1:1");
    } else if !broken(3) && (!case.safe() || case.origin_on_get) {
        req = req.with("origin", ORIGIN_VALUE);
    }
    req = match (broken(4), case.site, kind) {
        (true, _, _) => req.with("sec-fetch-site", "cross-site"),
        (false, 2, Kind::Page) => req
            .with("sec-fetch-site", "none")
            .with("sec-fetch-mode", "navigate"),
        (false, 1 | 2, _) => req.with("sec-fetch-site", "same-origin"),
        (false, _, _) => req,
    };
    if kind.bearer() {
        let token = match (broken(7), case.closed_token) {
            (false, _) => run.token.clone(),
            (true, true) => run.closed.clone(),
            (true, false) => Token::new([0xee; 32]),
        };
        req = req.with("authorization", &bearer_of(&token));
    }
    if matches!(kind, Kind::Events) && broken(7) && !case.unknown_path() {
        req.target = if case.closed_token {
            "/api/events".to_string()
        } else {
            format!("/api/events?ticket={}", "ee".repeat(32))
        };
    }
    if kind.nonce() && !broken(8) {
        req = req.with("tender-nonce", NONCE_HEX);
    }
    if kind.json() {
        req = req.with(
            "content-type",
            if broken(9) {
                "text/plain"
            } else {
                "application/json"
            },
        );
    } else if broken(9) && case.chunked {
        req = req.with("transfer-encoding", "chunked");
    } else if broken(9) {
        req = req.with("content-length", "5");
    }
    if broken(10) {
        req = req.with("content-length", "65537");
    }
    case.extra.iter().fold(req, |req, &(name, value)| {
        req.with(
            EXTRA_NAMES[usize::from(name)],
            EXTRA_VALUES[usize::from(value)],
        )
    })
}

/// The refusal of the first row `case` breaks, by what it built, or `None` when it passes.
fn expected(case: &Case) -> Option<Refusal> {
    let kind = case.kind;
    let broken = |row: usize| case.broken(row);
    let page = !case.unknown_path() && matches!(kind, Kind::Page);
    let unserved = case.unknown_path() || case.gated();
    let origin = broken(2) || (!broken(3) && (!case.safe() || case.origin_on_get));
    let none = !broken(4) && case.site == 2 && matches!(kind, Kind::Page);
    let body = broken(9) || broken(10);
    let rows = [
        (broken(0), Refusal::BadRequestLine),
        (broken(1), Refusal::WrongHost),
        (broken(2), Refusal::WrongOrigin),
        (!case.safe() && !origin, Refusal::NoOrigin),
        (
            broken(4) || (none && !(case.method() == Method::GET && page)),
            Refusal::CrossSite,
        ),
        (
            broken(5),
            Refusal::Preflight {
                allow: if unserved { "" } else { kind.allow() },
            },
        ),
        (
            broken(6) || case.gated(),
            if case.wrong_method && !case.gated() {
                Refusal::MethodNotAllowed {
                    allow: kind.allow(),
                }
            } else {
                Refusal::NotFound
            },
        ),
        (
            broken(7) && (kind.bearer() || matches!(kind, Kind::Events)),
            Refusal::Unauthorized,
        ),
        (broken(8) && kind.nonce(), Refusal::BadNonce),
        (kind.json() && broken(9), Refusal::NotJson),
        (!kind.json() && body, Refusal::UnexpectedBody),
        (broken(10), Refusal::TooLarge),
        (
            broken(11)
                && matches!(
                    kind,
                    Kind::BumpOnchainPayment
                        | Kind::CloseChannel
                        | Kind::Invoice
                        | Kind::OnchainPayment
                        | Kind::Payment
                ),
            Refusal::BadPath,
        ),
    ];
    rows.into_iter()
        .find_map(|(fails, refusal)| fails.then_some(refusal))
}

/// Whether the first failing row is at or past 9, for a request the session's key signs.
fn signed(case: &Case, refusal: Refusal) -> bool {
    case.kind.bearer()
        && matches!(
            refusal,
            Refusal::NotJson | Refusal::UnexpectedBody | Refusal::TooLarge | Refusal::BadPath
        )
}

proptest! {
    #[test]
    fn a_request_passes_exactly_when_every_check_holds_and_is_refused_at_the_first_that_fails(
        case in case()
    ) {
        let mut run = run();
        let req = build(&case, &run);
        let config = config_allowing(case.allow_send);
        let admission = admit(&req.parts(), &mut run.credentials, &config, run.now);
        match (expected(&case), admission) {
            (Some(want), Admission::Refuse { refusal, signing }) => {
                prop_assert_eq!(refusal, want);
                prop_assert_eq!(signing.is_some(), signed(&case, want), "{:?}", req);
                if let Some(signing) = signing {
                    prop_assert!(signing.key == run.key && signing.nonce == nonce());
                }
            }
            (None, Admission::Forward { route, signing }) => {
                prop_assert_eq!(Some(route.daemon_path()), case.kind.daemon_path());
                prop_assert_eq!(route.method(), case.method());
                prop_assert!(signing.key == run.key && signing.nonce == nonce());
            }
            (None, Admission::Ticket { signing, .. }) => {
                prop_assert!(matches!(case.kind, Kind::Ticket));
                prop_assert!(signing.key == run.key && signing.nonce == nonce());
            }
            (None, Admission::Exchange { .. }) => {
                prop_assert!(matches!(case.kind, Kind::Exchange));
            }
            (None, Admission::Serve(asset)) => {
                prop_assert_eq!(asset.path, case.kind.target(&run, false));
            }
            (None, Admission::Stream { .. }) => {
                prop_assert!(matches!(case.kind, Kind::Events));
            }
            (want, admission) => {
                prop_assert!(false, "{:?} for {:?}: {:?}", want, req, admission);
            }
        }
    }
}
