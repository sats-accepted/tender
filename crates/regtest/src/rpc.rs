//! Spec 00's flows on regtest: bitcoind's JSON-RPC, over the port a test's network publishes
//! on loopback or as `bitcoin-cli` arguments.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use serde_json::value::RawValue;
use serde_json::{Value, json};

use crate::Error;

/// Basic auth for the compose file's `-rpcuser=harness -rpcpassword=harness`.
const AUTHORIZATION: &str = "Basic aGFybmVzczpoYXJuZXNz";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const REPLY_TIMEOUT: Duration = Duration::from_secs(120);
const WALLET: &str = "harness";

/// What an RPC is addressed to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Endpoint {
    Node,
    /// The harness's wallet, which `bootstrap` creates.
    Wallet,
}

/// An RPC's parameters. A BTC amount goes as a string, which bitcoind reads exactly.
#[derive(Clone, Debug, PartialEq)]
pub enum Params {
    Named(Vec<(&'static str, Value)>),
    Positional(Vec<Value>),
}

/// The `bitcoin-cli` arguments for `method`, after the connection's own.
pub(crate) fn cli_args(endpoint: Endpoint, method: &str, params: &Params) -> Vec<String> {
    // bitcoin-cli takes a string bare and everything else as JSON.
    let text = |value: &Value| match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    let wallet = match endpoint {
        Endpoint::Node => None,
        Endpoint::Wallet => Some(format!("-rpcwallet={WALLET}")),
    };
    let (named, values): (_, Vec<String>) = match params {
        Params::Named(params) => (
            Some("-named".to_string()),
            params
                .iter()
                .map(|(name, value)| format!("{name}={}", text(value)))
                .collect(),
        ),
        Params::Positional(params) => (None, params.iter().map(text).collect()),
    };
    wallet
        .into_iter()
        .chain(named)
        .chain([method.to_string()])
        .chain(values)
        .collect()
}

/// Asks the bitcoind at `address` and returns its result's JSON as it wrote it.
pub(crate) fn call(
    address: SocketAddr,
    endpoint: Endpoint,
    method: &str,
    params: &Params,
) -> Result<String, Error> {
    let fail = |action| {
        move |source| Error::RpcIo {
            action,
            method: method.to_string(),
            address,
            source,
        }
    };
    let mut stream =
        TcpStream::connect_timeout(&address, CONNECT_TIMEOUT).map_err(fail("connecting to"))?;
    stream
        .set_nodelay(true)
        .and_then(|()| stream.set_read_timeout(Some(REPLY_TIMEOUT)))
        .and_then(|()| stream.set_write_timeout(Some(REPLY_TIMEOUT)))
        .map_err(fail("setting up the connection to"))?;
    stream
        .write_all(request(address, endpoint, method, params).as_bytes())
        .map_err(fail("writing to"))?;
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .map_err(fail("reading from"))?;
    result(method, &response)
}

/// The HTTP/1.0 request for `method`, so that bitcoind closes the connection after its reply.
fn request(address: SocketAddr, endpoint: Endpoint, method: &str, params: &Params) -> String {
    let path = match endpoint {
        Endpoint::Node => "/".to_string(),
        Endpoint::Wallet => format!("/wallet/{WALLET}"),
    };
    let params = match params {
        Params::Named(params) => Value::Object(
            params
                .iter()
                .map(|(name, value)| ((*name).to_string(), value.clone()))
                .collect(),
        ),
        Params::Positional(params) => Value::Array(params.clone()),
    };
    let body = json!({"method": method, "params": params}).to_string();
    format!(
        "POST {path} HTTP/1.0\r\nHost: {address}\r\nAuthorization: {AUTHORIZATION}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

/// The result in bitcoind's `response`, or the error it names.
fn result(method: &str, response: &str) -> Result<String, Error> {
    let unreadable = || Error::RpcReply {
        method: method.to_string(),
        response: response.to_string(),
    };
    let (head, body) = response.split_once("\r\n\r\n").ok_or_else(unreadable)?;
    let ok = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        == Some("200");
    let reply: HashMap<String, &RawValue> = serde_json::from_str(body).map_err(|_| unreadable())?;
    // A refusal comes as HTTP 500, 404 or 400 with the error in the body
    // (`src/httprpc.cpp`, `JSONErrorReply`, at v32.1).
    match reply.get("error").map(|error| error.get()) {
        None | Some("null") => reply
            .get("result")
            .filter(|_| ok)
            .map(|result| result.get().to_string())
            .ok_or_else(unreadable),
        Some(error) => {
            let error: Value = serde_json::from_str(error).map_err(|_| unreadable())?;
            let code = error.get("code").and_then(Value::as_i64);
            let message = error.get("message").and_then(Value::as_str);
            let (code, message) = code.zip(message).ok_or_else(unreadable)?;
            Err(Error::Rpc {
                method: method.to_string(),
                code,
                message: message.to_string(),
            })
        }
    }
}

/// The text of a `result` that is a JSON string.
pub(crate) fn unquoted(method: &str, result: String) -> Result<String, Error> {
    serde_json::from_str(&result).map_err(|source| Error::Json {
        command: method.to_string(),
        output: result,
        source,
    })
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::thread;

    use super::*;

    fn response(status: &str, body: &str) -> String {
        format!("HTTP/1.0 {status}\r\nContent-Type: application/json\r\n\r\n{body}")
    }

    #[test]
    fn a_request_frames_its_body_for_the_endpoint_it_names() {
        let address = SocketAddr::from(([127, 0, 0, 1], 18443));
        let body = r#"{"method":"getblockhash","params":[7]}"#;
        assert_eq!(
            request(
                address,
                Endpoint::Node,
                "getblockhash",
                &Params::Positional(vec![json!(7)])
            ),
            format!(
                "POST / HTTP/1.0\r\nHost: 127.0.0.1:18443\r\n\
                 Authorization: Basic aGFybmVzczpoYXJuZXNz\r\n\
                 Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
        );
        let named = request(
            address,
            Endpoint::Wallet,
            "sendmany",
            &Params::Named(vec![("amounts", json!({"a": "0.00020000"}))]),
        );
        assert!(
            named.starts_with("POST /wallet/harness HTTP/1.0\r\n"),
            "{named}"
        );
        assert!(
            named.ends_with(r#"{"method":"sendmany","params":{"amounts":{"a":"0.00020000"}}}"#),
            "{named}"
        );
    }

    #[test]
    fn the_cli_takes_strings_bare_and_named_parameters_as_pairs() {
        assert_eq!(
            cli_args(
                Endpoint::Node,
                "getrawtransaction",
                &Params::Positional(vec![json!("ab"), json!(true)])
            ),
            ["getrawtransaction", "ab", "true"]
        );
        assert_eq!(
            cli_args(
                Endpoint::Wallet,
                "lockunspent",
                &Params::Named(vec![
                    ("unlock", json!(true)),
                    ("transactions", json!([{"txid": "ab", "vout": 1}])),
                ])
            ),
            [
                "-rpcwallet=harness",
                "-named",
                "lockunspent",
                "unlock=true",
                r#"transactions=[{"txid":"ab","vout":1}]"#,
            ]
        );
    }

    #[test]
    fn a_result_keeps_the_decimals_bitcoind_wrote() {
        let body = r#"{"result":{"fee":0.00020000,"n":1.10000000},"error":null,"id":null}"#;
        let raw = result("getmempoolentry", &response("200 OK", body)).unwrap();
        assert_eq!(raw, r#"{"fee":0.00020000,"n":1.10000000}"#);
        assert_eq!(crate::btc_in_sats(&raw, "fee"), Some(20_000));
    }

    #[test]
    fn a_string_result_is_unquoted_and_anything_else_is_refused_as_text() {
        let body = r#"{"result":"bcrt1qabc","error":null,"id":null}"#;
        let raw = result("getnewaddress", &response("200 OK", body)).unwrap();
        assert_eq!(unquoted("getnewaddress", raw).unwrap(), "bcrt1qabc");
        assert!(matches!(
            unquoted("getblockcount", "101".to_string()),
            Err(Error::Json { output, .. }) if output == "101"
        ));
    }

    #[test]
    fn a_refusal_carries_bitcoinds_code_and_message_whatever_its_status() {
        for (status, code, message) in [
            ("500 Internal Server Error", -5, "No such transaction"),
            ("404 Not Found", -32601, "Method not found"),
        ] {
            let body = format!(
                r#"{{"result":null,"error":{{"code":{code},"message":"{message}"}},"id":null}}"#
            );
            assert!(matches!(
                result("getrawtransaction", &response(status, &body)),
                Err(Error::Rpc { method, code: got, message: said })
                    if method == "getrawtransaction" && got == code && said == message
            ));
        }
    }

    #[test]
    fn a_reply_that_is_no_rpc_answer_is_kept_whole() {
        for reply in [
            response("401 Unauthorized", ""),
            response("503 Service Unavailable", "Work queue depth exceeded"),
            response("500 Internal Server Error", r#"{"result":1,"error":null}"#),
            response("200 OK", r#"{"error":null}"#),
            "HTTP/1.0 200 OK".to_string(),
        ] {
            assert!(matches!(
                result("getblockcount", &reply),
                Err(Error::RpcReply { response, .. }) if response == reply
            ));
        }
    }

    #[test]
    fn a_call_sends_its_request_and_reads_the_reply_to_the_close() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let sent = request(
            address,
            Endpoint::Node,
            "getblockcount",
            &Params::Positional(Vec::new()),
        );
        let length = sent.len();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut received = vec![0; length];
            stream.read_exact(&mut received).unwrap();
            let body = r#"{"result":101,"error":null,"id":null}"#;
            stream
                .write_all(response("200 OK", body).as_bytes())
                .unwrap();
            String::from_utf8(received).unwrap()
        });
        let reply = call(
            address,
            Endpoint::Node,
            "getblockcount",
            &Params::Positional(Vec::new()),
        );
        assert_eq!(reply.unwrap(), "101");
        assert_eq!(server.join().unwrap(), sent);
    }
}
