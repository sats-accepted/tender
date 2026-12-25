//! Spec 01, The web bridge: the page's golden fixtures, written from `tender-api`'s own types
//! so the page's decoders are tested against what the daemon serializes. A variant added to one
//! of those types fails to compile here until it has a fixture.

use std::fs;
use std::path::{Path, PathBuf};

use http::StatusCode;
use serde::Serialize;
use serde_json::{Value, json};
use tender_api::{
    Address, Balance, Changed, Channel, ChannelState, Channels, Commitments, EVENT_INVOICE_EXPIRED,
    EVENT_INVOICE_PAID, EVENT_INVOICE_PAYMENT_FAILED, EVENT_LAGGED, EVENT_NAMES,
    EVENT_ONCHAIN_PAYMENT_BUMP_FAILED, EVENT_ONCHAIN_PAYMENT_CONFIRMED,
    EVENT_ONCHAIN_PAYMENT_CONFIRMING, EVENT_ONCHAIN_PAYMENT_CONFLICTED,
    EVENT_ONCHAIN_PAYMENT_FAILED, EVENT_ONCHAIN_RECEIVED, EVENT_PAYMENT_FAILED,
    EVENT_PAYMENT_SUCCEEDED, EVENT_SPLICE_IN_CONFIRMED, EVENT_SPLICE_IN_FAILED,
    EVENT_SPLICE_IN_HELD, EVENT_SPLICE_IN_STARTED, Failure, Fee, HeldPart, Invoice, InvoiceState,
    Lagged, MsatString, Node, Payment, PaymentState, PendingPart,
};
use tender_core::amount::Msat;

use crate::credential::{Code, LinkId};
use crate::mac::{self, Nonce};

/// Set to `write` by `just web-fixtures`, which rewrites the fixtures instead of comparing.
const WRITE: &str = "TENDER_WEB_FIXTURES";

fn msat(amount: u64) -> MsatString {
    MsatString(Msat(amount))
}

fn hash(byte: &str) -> String {
    byte.repeat(32)
}

fn page() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("page")
}

/// Compares `text` with the file at `relative` under the page, or writes it there.
fn golden(relative: &str, text: &str) {
    let path = page().join(relative);
    if std::env::var(WRITE).as_deref() == Ok("write") {
        fs::write(&path, text).unwrap();
    } else {
        let found = fs::read_to_string(&path).unwrap_or_default();
        assert!(
            found == text,
            "{} differs from what tender-api serializes; run `just web-fixtures`",
            path.display()
        );
    }
}

fn json_fixture(name: &str, value: &impl Serialize) {
    let text = serde_json::to_string_pretty(value).unwrap() + "\n";
    golden(&format!("fixtures/{name}.json"), &text);
}

/// Asserts that `samples` reach every one of `arms` arms of `arm`, an exhaustive match.
fn covers<T>(samples: &[T], arm: fn(&T) -> usize, arms: usize) {
    let mut reached: Vec<usize> = samples.iter().map(arm).collect();
    reached.sort_unstable();
    reached.dedup();
    assert_eq!(reached, (0..arms).collect::<Vec<_>>());
}

fn pending_parts() -> Vec<PendingPart> {
    let parts = vec![
        PendingPart::BelowDust {
            amount_msat: msat(1_000),
            added_msat: msat(2_000),
            limit_msat: msat(330_000),
        },
        PendingPart::BelowFee {
            amount_msat: msat(5_000),
            fee_rate_sat_per_vb: 2,
        },
        PendingPart::Closing {
            amount_msat: msat(3_000),
            channel_id: hash("cc"),
            unlock_height: Some(144),
        },
        PendingPart::Closing {
            amount_msat: msat(4_000),
            channel_id: hash("dd"),
            unlock_height: None,
        },
        PendingPart::FeeOverLimit {
            amount_msat: msat(100_000),
            estimate_sat_per_vb: 60,
            limit_sat_per_vb: 50,
        },
        PendingPart::FeeOverShare {
            amount_msat: msat(200_000),
            fee_msat: msat(30_000),
            max_share_percent: 10,
        },
        PendingPart::IncomingPayment {
            amount_msat: msat(7_000),
        },
        PendingPart::NoChannel {
            amount_msat: msat(8_000),
        },
        PendingPart::Outgoing {
            amount_msat: msat(13_000),
            payment_hash: hash("ee"),
            timeout_height: 344,
        },
        PendingPart::Splicing {
            amount_msat: msat(9_000),
            txid: Some(hash("aa")),
            confirmations: Some(1),
        },
        PendingPart::Splicing {
            amount_msat: msat(10_000),
            txid: None,
            confirmations: None,
        },
        PendingPart::Unconfirmed {
            amount_msat: msat(11_000),
            txid: hash("bb"),
        },
        PendingPart::Waiting {
            amount_msat: msat(12_000),
        },
    ];
    covers(
        &parts,
        |part| match part {
            PendingPart::BelowDust { .. } => 0,
            PendingPart::BelowFee { .. } => 1,
            PendingPart::Closing { .. } => 2,
            PendingPart::FeeOverLimit { .. } => 3,
            PendingPart::FeeOverShare { .. } => 4,
            PendingPart::IncomingPayment { .. } => 5,
            PendingPart::NoChannel { .. } => 6,
            PendingPart::Outgoing { .. } => 7,
            PendingPart::Splicing { .. } => 8,
            PendingPart::Unconfirmed { .. } => 9,
            PendingPart::Waiting { .. } => 10,
        },
        11,
    );
    parts
}

fn balances() -> Vec<Balance> {
    let pending = pending_parts();
    let sum = pending
        .iter()
        .map(|part| match part {
            PendingPart::BelowDust { amount_msat, .. }
            | PendingPart::BelowFee { amount_msat, .. }
            | PendingPart::Closing { amount_msat, .. }
            | PendingPart::FeeOverLimit { amount_msat, .. }
            | PendingPart::FeeOverShare { amount_msat, .. }
            | PendingPart::IncomingPayment { amount_msat }
            | PendingPart::NoChannel { amount_msat }
            | PendingPart::Outgoing { amount_msat, .. }
            | PendingPart::Splicing { amount_msat, .. }
            | PendingPart::Unconfirmed { amount_msat, .. }
            | PendingPart::Waiting { amount_msat } => amount_msat.0.0,
        })
        .sum();
    vec![
        Balance {
            spendable_msat: msat(u64::MAX),
            pending_msat: msat(sum),
            pending,
            uncounted: true,
            synced_at: Some("2026-12-22T10:00:00Z".to_string()),
            lightning_synced_at: Some("2026-12-22T10:00:05Z".to_string()),
            onchain_synced_at: Some("2026-12-22T10:00:00Z".to_string()),
        },
        Balance {
            spendable_msat: msat(0),
            pending_msat: msat(0),
            pending: Vec::new(),
            uncounted: false,
            synced_at: None,
            lightning_synced_at: Some("2026-12-22T10:00:05Z".to_string()),
            onchain_synced_at: None,
        },
    ]
}

fn held_parts() -> Vec<HeldPart> {
    let parts = vec![
        HeldPart::FeeOverLimit {
            amount_msat: msat(100_000),
            estimate_sat_per_vb: 60,
            limit_sat_per_vb: 50,
        },
        HeldPart::FeeOverShare {
            amount_msat: msat(200_000),
            fee_msat: msat(30_000),
            max_share_percent: 10,
        },
    ];
    covers(
        &parts,
        |part| match part {
            HeldPart::FeeOverLimit { .. } => 0,
            HeldPart::FeeOverShare { .. } => 1,
        },
        2,
    );
    parts
}

fn channel(state: ChannelState, commitments: Option<Commitments>, funded: bool) -> Channel {
    Channel {
        channel_id: hash("cc"),
        counterparty: format!("02{}", hash("dd")),
        state,
        capacity_msat: msat(1_000_000_000),
        spendable_msat: msat(400_000_000),
        receivable_msat: msat(590_000_000),
        funding_txid: funded.then(|| hash("ee")),
        funding_vout: funded.then_some(1),
        confirmations: funded.then_some(3),
        zero_conf: funded.then_some(true),
        commitments,
    }
}

fn channels() -> Channels {
    let channels = vec![
        channel(ChannelState::Closing, Some(Commitments::Anchors), true),
        channel(ChannelState::Offline, Some(Commitments::Other), true),
        channel(ChannelState::Opening, None, false),
        channel(ChannelState::Usable, Some(Commitments::ZeroFee), true),
    ];
    covers(
        &channels,
        |channel| match channel.state {
            ChannelState::Closing => 0,
            ChannelState::Offline => 1,
            ChannelState::Opening => 2,
            ChannelState::Usable => 3,
        },
        4,
    );
    covers(
        &channels,
        |channel| match channel.commitments {
            Some(Commitments::Anchors) => 0,
            Some(Commitments::Other) => 1,
            Some(Commitments::ZeroFee) => 2,
            None => 3,
        },
        4,
    );
    Channels { channels }
}

fn overcharged() -> Failure {
    Failure {
        reason: "lsp_overcharged".to_string(),
        withheld_msat: Some(msat(3_000)),
        quoted_msat: Some(msat(2_000)),
    }
}

fn invoice(state: InvoiceState) -> Invoice {
    let bolt11 = "lnbcrt10u1pexample".to_string();
    Invoice {
        payment_hash: hash("11"),
        qr: format!("bitcoin:?lightning={}", bolt11.to_uppercase()),
        bolt11,
        amount_msat: Some(msat(1_000_000)),
        description: "coffee".to_string(),
        expires_at: Some("2026-12-22T11:00:00Z".to_string()),
        state,
        received_msat: None,
        withheld_msat: None,
        lsp_fee_msat: None,
        failure: None,
    }
}

fn invoices() -> Vec<Invoice> {
    let invoices = vec![
        invoice(InvoiceState::Expired),
        invoice(InvoiceState::Open),
        Invoice {
            failure: Some(overcharged()),
            ..invoice(InvoiceState::Open)
        },
        Invoice {
            received_msat: Some(msat(990_000)),
            withheld_msat: Some(msat(10_000)),
            ..invoice(InvoiceState::Paid)
        },
    ];
    covers(
        &invoices,
        |invoice| match invoice.state {
            InvoiceState::Expired => 0,
            InvoiceState::Open => 1,
            InvoiceState::Paid => 2,
        },
        3,
    );
    invoices
}

fn made() -> Invoice {
    Invoice {
        lsp_fee_msat: Some(msat(10_000)),
        ..invoice(InvoiceState::Open)
    }
}

fn payment(state: PaymentState) -> Payment {
    Payment {
        payment_hash: hash("22"),
        amount_msat: Some(msat(50_000)),
        state,
        fee_msat: Fee::NotYet,
        failure: None,
    }
}

fn payments() -> Vec<Payment> {
    let payments = vec![
        payment(PaymentState::Failed),
        Payment {
            failure: Some(plain("route_not_found")),
            ..payment(PaymentState::Failed)
        },
        payment(PaymentState::Pending),
        Payment {
            fee_msat: Fee::Known(msat(12)),
            ..payment(PaymentState::Succeeded)
        },
        Payment {
            fee_msat: Fee::Unknown,
            amount_msat: None,
            ..payment(PaymentState::Succeeded)
        },
    ];
    covers(
        &payments,
        |payment| match payment.state {
            PaymentState::Failed => 0,
            PaymentState::Pending => 1,
            PaymentState::Succeeded => 2,
        },
        3,
    );
    covers(
        &payments,
        |payment| match payment.fee_msat {
            Fee::Known(_) => 0,
            Fee::NotYet => 1,
            Fee::Unknown => 2,
        },
        3,
    );
    payments
}

fn address() -> Address {
    Address {
        address: "bcrt1qfixtureaddress".to_string(),
        qr: "bitcoin:BCRT1QFIXTUREADDRESS".to_string(),
    }
}

fn changed(path: String) -> Changed {
    Changed {
        path,
        failure: None,
        held: None,
    }
}

fn plain(reason: &str) -> Failure {
    Failure {
        reason: reason.to_string(),
        withheld_msat: None,
        quoted_msat: None,
    }
}

/// An event's data as the daemon writes it for `name`.
fn event_data(name: &str) -> Value {
    let invoice = format!("/invoices/{}", hash("11"));
    let onchain_payment = format!("/onchain-payments/{}", hash("33"));
    let payment = format!("/payments/{}", hash("22"));
    let with_failure = |path, failure| Changed {
        failure: Some(failure),
        ..changed(path)
    };
    match name {
        EVENT_INVOICE_EXPIRED | EVENT_INVOICE_PAID => json!(changed(invoice)),
        EVENT_INVOICE_PAYMENT_FAILED => json!(with_failure(invoice, overcharged())),
        EVENT_LAGGED => json!(Lagged { missed: 3 }),
        EVENT_ONCHAIN_PAYMENT_BUMP_FAILED => {
            json!(with_failure(onchain_payment, plain("fee_rate_too_low")))
        }
        EVENT_ONCHAIN_PAYMENT_CONFIRMED
        | EVENT_ONCHAIN_PAYMENT_CONFIRMING
        | EVENT_ONCHAIN_PAYMENT_CONFLICTED => json!(changed(onchain_payment)),
        EVENT_ONCHAIN_PAYMENT_FAILED => {
            json!(with_failure(onchain_payment, plain("peer_disconnected")))
        }
        EVENT_ONCHAIN_RECEIVED | EVENT_SPLICE_IN_CONFIRMED | EVENT_SPLICE_IN_STARTED => {
            json!(changed("/balance".to_string()))
        }
        EVENT_PAYMENT_FAILED => json!(with_failure(payment, plain("route_not_found"))),
        EVENT_PAYMENT_SUCCEEDED => json!(changed(payment)),
        EVENT_SPLICE_IN_FAILED => json!(with_failure("/balance".to_string(), plain("conflicted"))),
        EVENT_SPLICE_IN_HELD => json!(Changed {
            held: held_parts().into_iter().next(),
            ..changed("/balance".to_string())
        }),
        other => panic!("event {other} has no fixture: add its data here"),
    }
}

fn events() -> Vec<Value> {
    let mut events: Vec<Value> = EVENT_NAMES
        .iter()
        .map(|&name| json!({ "event": name, "data": event_data(name).to_string() }))
        .collect();
    events.extend(held_parts().into_iter().skip(1).map(|held| {
        let data = Changed {
            held: Some(held),
            ..changed("/balance".to_string())
        };
        json!({ "event": EVENT_SPLICE_IN_HELD, "data": json!(data).to_string() })
    }));
    events
}

/// One invalid fixture: what `decoder` must refuse `value` with.
fn invalid(kind: &str, decoder: &str, value: Value) -> Value {
    let mut fixture = json!({ "kind": kind, "decoder": decoder });
    fixture["value"] = value;
    fixture
}

fn with(mut value: Value, edit: impl FnOnce(&mut Value)) -> Value {
    edit(&mut value);
    value
}

fn without(value: Value, field: &str) -> Value {
    with(value, |value| {
        value.as_object_mut().map(|fields| fields.remove(field));
    })
}

fn event(name: &str, edit: impl FnOnce(&mut Value)) -> Value {
    let data = with(event_data(name), edit);
    json!({ "event": name, "data": data.to_string() })
}

fn invalid_balances() -> Vec<Value> {
    let balance = json!(balances().into_iter().next());
    let part = |reason: &str| {
        balance["pending"]
            .as_array()
            .and_then(|parts| parts.iter().position(|part| part["reason"] == reason))
            .unwrap()
    };
    let edited = |kind: &str, edit: &dyn Fn(&mut Value)| {
        invalid(kind, "balance", with(balance.clone(), edit))
    };
    let (below_fee, share) = (part("below_fee"), part("fee_over_share"));
    let (closing, outgoing) = (part("closing"), part("outgoing"));
    let (splicing, unconfirmed) = (part("splicing"), part("unconfirmed"));
    let time = |field: &'static str| {
        let mut fixture = edited("SyncedAt", &|b| b[field] = json!("2026-02-29T10:00:00Z"));
        fixture["field"] = json!(field);
        fixture
    };
    vec![
        edited("EmptyPendingChannelId", &|b| {
            b["pending"][closing]["channel_id"] = json!("");
        }),
        edited("EmptyPendingPaymentHash", &|b| {
            b["pending"][outgoing]["payment_hash"] = json!("");
        }),
        edited("EmptyPendingTxid", &|b| {
            b["pending"][unconfirmed]["txid"] = json!("");
        }),
        edited("HalfSignedSplice", &|b| {
            b["pending"][splicing]["confirmations"] = Value::Null;
        }),
        edited("InvalidFeeRate", &|b| {
            b["pending"][below_fee]["fee_rate_sat_per_vb"] = json!(0);
        }),
        edited("InvalidFeeShare", &|b| {
            b["pending"][share]["max_share_percent"] = json!(100);
        }),
        edited("Malformed", &|b| b["spendable_msat"] = json!(" 12")),
        edited("Malformed", &|b| {
            b["spendable_msat"] = json!("18446744073709551616");
        }),
        edited("Malformed", &|b| {
            b["pending"][0]["reason"] = json!("refunded");
        }),
        edited("PendingSumMismatch", &|b| b["pending_msat"] = json!("1")),
        time("lightning_synced_at"),
        time("onchain_synced_at"),
        time("synced_at"),
    ]
}

fn invalid_invoices() -> Vec<Value> {
    let open = json!(invoice(InvoiceState::Open));
    let paid = json!(invoices().into_iter().nth(3));
    let made = json!(made());
    let failure = |failure: Value| with(open.clone(), |i| i["failure"] = failure);
    vec![
        invalid(
            "EmptyFailureReason",
            "invoice",
            failure(json!({ "reason": "" })),
        ),
        invalid(
            "EndedInvoiceWithFailure",
            "invoice",
            with(paid.clone(), |i| i["failure"] = json!(overcharged())),
        ),
        invalid(
            "LspFeeNotBelowAmount",
            "made",
            with(made.clone(), |i| {
                let amount = i["amount_msat"].clone();
                i["lsp_fee_msat"] = amount;
            }),
        ),
        invalid(
            "MadeEnded",
            "made",
            with(made.clone(), |i| i["state"] = json!("expired")),
        ),
        invalid(
            "MadeWithoutAmount",
            "made",
            with(made.clone(), |i| i["amount_msat"] = Value::Null),
        ),
        invalid("NoLspFee", "made", without(made, "lsp_fee_msat")),
        invalid(
            "PaidMissingAmounts",
            "invoice",
            without(paid, "withheld_msat"),
        ),
        invalid(
            "QuotedWithoutWithheld",
            "invoice",
            failure(json!({ "reason": "lsp_overcharged", "quoted_msat": "2000" })),
        ),
        invalid(
            "UnpaidWithAmounts",
            "invoice",
            with(open, |i| i["received_msat"] = json!("1")),
        ),
    ]
}

fn invalid_payments() -> Vec<Value> {
    let succeeded = json!(payments().into_iter().nth(3));
    vec![
        invalid(
            "NonFailedPaymentWithFailure",
            "payment",
            with(succeeded.clone(), |p| p["failure"] = json!(overcharged())),
        ),
        invalid(
            "SucceededMissingFee",
            "payment",
            without(succeeded, "fee_msat"),
        ),
        invalid(
            "UnsucceededWithFee",
            "payment",
            with(json!(payment(PaymentState::Pending)), |p| {
                p["fee_msat"] = json!("1");
            }),
        ),
    ]
}

fn invalid_events() -> Vec<Value> {
    let removed = |field: &'static str| {
        move |data: &mut Value| {
            data.as_object_mut().map(|fields| fields.remove(field));
        }
    };
    vec![
        invalid(
            "EventMissingFailure",
            "event",
            event(EVENT_PAYMENT_FAILED, removed("failure")),
        ),
        invalid(
            "EventMissingHeld",
            "event",
            event(EVENT_SPLICE_IN_HELD, removed("held")),
        ),
        invalid(
            "EventWithUnexpectedFailure",
            "event",
            event(EVENT_INVOICE_PAID, |d| d["failure"] = json!(overcharged())),
        ),
        invalid(
            "EventWithUnexpectedHeld",
            "event",
            event(EVENT_INVOICE_PAID, |d| {
                d["held"] = json!(held_parts().into_iter().next());
            }),
        ),
    ]
}

fn invalid_others() -> Vec<Value> {
    let channels = json!(channels());
    let channel = |kind: &str, index: usize, field: &str, value: Value| {
        invalid(
            kind,
            "channels",
            with(channels.clone(), |c| c["channels"][index][field] = value),
        )
    };
    vec![
        channel("ConfirmationsWithoutFunding", 2, "confirmations", json!(1)),
        channel("HalfAFunding", 0, "funding_vout", Value::Null),
        channel("Malformed", 0, "state", json!("frozen")),
        invalid(
            "EmptyAddress",
            "address",
            json!(Address {
                address: String::new(),
                ..address()
            }),
        ),
        invalid(
            "EmptyAddressQr",
            "address",
            json!(Address {
                qr: String::new(),
                ..address()
            }),
        ),
        invalid("Malformed", "address", without(json!(address()), "qr")),
        invalid("EmptyNodeId", "node", json!(Node { id: String::new() })),
    ]
}

/// One fixture per invariant the page's decoders hold, named after the CLI's `InvalidResponse`
/// variant it shares, and the shapes no `tender-api` value has.
fn invalids() -> Vec<Value> {
    [
        invalid_balances(),
        invalid_events(),
        invalid_invoices(),
        invalid_others(),
        invalid_payments(),
    ]
    .concat()
}

/// The MAC and link id vectors of `mac`'s own tests, for the page's.
fn vectors() -> Value {
    let key: [u8; 32] = std::array::from_fn(|i| u8::try_from(i).unwrap());
    let nonce: [u8; 16] = std::array::from_fn(|i| 0xa0 + u8::try_from(i).unwrap());
    let body = r#"{"id":"07"}"#;
    let nonce_hex = crate::hex::encode(&nonce);
    let mac = mac::sign(
        &Code::new(key),
        &Nonce::from_hex(nonce_hex.as_bytes()).unwrap(),
        StatusCode::OK,
        body.as_bytes(),
    );
    let code = [0x42; 32];
    // The id `mac`'s own test pins.
    let id = "44325f52d4a244e2bd6eb03862089cbe81e4a10aaa8c5bc8357213ac88db1a9d";
    assert_eq!(
        mac::link_id(&Code::new(code)),
        LinkId::new(crate::hex::decode(id.as_bytes()).unwrap())
    );
    json!({
        "mac": {
            "key": crate::hex::encode(&key),
            "nonce": nonce_hex,
            "status": 200,
            "body": body,
            "mac": mac.to_string(),
        },
        "link": {
            "code": crate::hex::encode(&code),
            "id": id,
        },
    })
}

#[test]
fn the_pages_fixtures_are_what_tender_api_serializes() {
    json_fixture("address", &address());
    json_fixture("balance", &balances());
    json_fixture("channels", &channels());
    json_fixture("events", &events());
    json_fixture("invalid", &invalids());
    json_fixture("invoices", &invoices());
    json_fixture("made", &made());
    json_fixture(
        "node",
        &Node {
            id: format!("02{}", hash("ab")),
        },
    );
    json_fixture("payments", &payments());
    json_fixture("vectors", &vectors());
    let names = EVENT_NAMES
        .iter()
        .map(|name| format!("  {name:?},"))
        .collect::<Vec<_>>()
        .join("\n");
    golden(
        "src/event-names.ts",
        &format!(
            "// Spec 01, The web bridge: written by `just web-fixtures` from tender-api's \
             EVENT_NAMES.\nexport const EVENT_NAMES = [\n{names}\n] as const;\n"
        ),
    );
}

/// The files a compiled module imports, resolved against the path it is served at.
fn imports(served: &str, body: &str) -> Vec<String> {
    let dir = served.rsplit_once('/').map_or("", |(dir, _)| dir);
    body.lines()
        .filter_map(|line| line.split_once(" from \"").map(|(_, rest)| rest))
        .filter_map(|rest| rest.split_once('"').map(|(target, _)| target))
        .filter_map(|target| target.strip_prefix("./"))
        .map(|target| format!("{dir}/{target}"))
        .collect()
}

#[test]
fn the_bridge_serves_the_page_and_every_module_it_imports_and_no_test() {
    let paths: Vec<&str> = crate::ASSETS.iter().map(|asset| asset.path).collect();
    for path in ["/", "/style.css", "/main.js", "/vendor/qrcodegen.js"] {
        assert!(paths.contains(&path), "{path} is not served: {paths:?}");
    }
    assert!(
        paths.iter().all(|path| !path.contains(".test.")),
        "{paths:?}"
    );
    let scripts = crate::ASSETS
        .iter()
        .filter(|asset| asset.content_type.starts_with("text/javascript"));
    let imported: Vec<(&str, String)> = scripts
        .flat_map(|asset| {
            let body = std::str::from_utf8(asset.body).unwrap();
            imports(asset.path, body)
                .into_iter()
                .map(|import| (asset.path, import))
        })
        .collect();
    assert!(imported.contains(&("/qr.js", "/vendor/qrcodegen.js".to_string())));
    for (path, import) in &imported {
        assert!(paths.contains(&import.as_str()), "{path} imports {import}");
    }
    let index = crate::ASSETS
        .iter()
        .find(|asset| asset.path == "/")
        .unwrap();
    assert!(
        std::str::from_utf8(index.body)
            .unwrap()
            .contains(r#"<script type="module" src="/main.js">"#)
    );
}
